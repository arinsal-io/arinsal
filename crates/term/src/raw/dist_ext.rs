//! The `ErtsDistExternal` a message heap buffer carries after its words.
//!
//! Port of erts/emulator/beam/external.h (`erts_get_dist_ext`: the descriptor at
//! `&hfrag->mem[hfrag->used_size]`) and external.c (`erts_dist_ext_size`,
//! `erts_make_dist_ext_copy` placement, `erts_dist_ext_frag`, `erts_free_dist_ext_copy`),
//! OTP-29.1.1. All `unsafe` for the descriptor in its buffer lives here.

use crate::dist_ext::{ErtsAtomTranslationTable, ErtsDistExternal, ErtsDistExternalData};
use crate::message::{HeapFragment, MessageData, NodeFragment};
use crate::{Atom, DistEntryHead, OwnedBinaryRef, RefcBinary};
use arinsal_alloc::raw::BinaryView;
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
    // SAFETY: the input or its counted Binary keeps both pointers in the same live allocation.
    let len = unsafe { ext_endp.offset_from_unsigned(extp) };
    // SAFETY: `ErtsDistExternalData` keeps `extp <= ext_endp` within one allocation: the input
    // buffer its lifetime borrows, or the Binary its counted `binp` keeps; the caller ties the
    // result to a borrow of that data.
    unsafe { std::slice::from_raw_parts(extp, len) }
}

impl ErtsDistExternalData<'_> {
    /// `binp`, live while the data slot is borrowed.
    // Port of erts/emulator/beam/external.c (dec_term: `edep->data->binp`), OTP-29.1.1.
    pub fn binary(&self) -> Option<BinaryView<'_>> {
        let binp = self.binp?;
        // SAFETY: the stack slot borrows its caller's Binary, or this copy owns a count.
        Some(unsafe { BinaryView::from_header(binp.as_ptr()) })
    }

    // Port of erts/emulator/beam/external.c (erts_decode_dist_ext_size, payload), OTP-29.1.1.
    fn set_binary(&mut self, bin: OwnedBinaryRef, size: usize) {
        self.extp = bin.payload_ptr();
        self.ext_endp = self.extp.wrapping_add(size);
        self.binp = NonNull::new(bin.into_raw().cast_mut());
    }

    // Port of erts/emulator/beam/external.c (erts_free_dist_ext_copy), OTP-29.1.1.
    fn release_binary(&mut self) {
        if let Some(binp) = self.binary() {
            binp.release_count();
        }
        self.binp = None;
    }

    // Port of erts/emulator/beam/external.c (erts_dist_ext_frag), OTP-29.1.1.
    fn frag(&self) -> ErtsDistExternalData<'static> {
        let mut data = ErtsDistExternalData {
            seq_id: self.seq_id,
            frag_id: self.frag_id,
            extp: self.extp,
            ext_endp: self.ext_endp,
            binp: None,
            input: std::marker::PhantomData,
        };
        if let Some(binp) = self.binary() {
            data.binp = NonNull::new(OwnedBinaryRef::retain(binp).into_raw().cast_mut());
        } else {
            let ext = self.ext();
            let mut bin = RefcBinary::new_uninit(ext.len());
            bin.bytes_mut_unique()
                .expect("a new Binary is unique")
                .copy_from_slice(ext);
            data.set_binary(bin.into_reference(), ext.len());
        }
        data
    }
}

// Port of erts/emulator/beam/external.c (erts_decode_dist_ext_size, payload), OTP-29.1.1.
pub(crate) fn join_fragments(data: &mut [ErtsDistExternalData<'_>]) {
    let size = data.iter().map(|slot| slot.ext().len()).sum();
    let mut bin = RefcBinary::new_uninit(size);
    let buf = bin.bytes_mut_unique().expect("a new Binary is unique");
    let mut at = 0;
    for slot in &mut *data {
        let ext = slot.ext();
        buf[at..at + ext.len()].copy_from_slice(ext);
        at += ext.len();
        slot.release_binary();
        slot.extp = NonNull::<u8>::dangling().as_ptr();
        slot.ext_endp = slot.extp;
    }
    data[0].frag_id = 1;
    data[0].set_binary(bin.into_reference(), size);
}

/// `edep->data[0..n]` of an `ErtsDistExternal`.
pub(crate) fn data_array<'d, 'a>(
    data: NonNull<[ErtsDistExternalData<'a>]>,
) -> &'d [ErtsDistExternalData<'a>] {
    // SAFETY: `data` is the caller's `ede_data` a stack `ErtsDistExternal` borrows for `'a`, or
    // the initialized `data[]` slots after the `attab` of a copy (`ExternalHeader::place`),
    // freed only with it; the caller ties the result to a borrow of the descriptor.
    unsafe { data.as_ref() }
}

/// `edep->data[0..n]` of an exclusively borrowed `ErtsDistExternal`.
pub(crate) fn data_array_mut<'d, 'a>(
    data: NonNull<[ErtsDistExternalData<'a>]>,
) -> &'d mut [ErtsDistExternalData<'a>] {
    // SAFETY: as `data_array`; the caller ties the result to an exclusive borrow of the
    // descriptor, the only path to its `data[]`.
    unsafe { &mut *data.as_ptr() }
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
        crate::raw::ref_dist_entry(NonNull::from(dep));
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
        crate::raw::deref_dist_entry(self.0);
    }
}

/// What `erts_make_dist_ext_copy` writes into its destination: the fields of the copy, with
/// the counted `dep` and the data whose Binary the copy owns, and `attab` truncated to
/// `attab.size`.
pub struct DistExtCopy<'a> {
    dep: Option<DistEntryRef>,
    mld: Option<crate::monitor_link::MonLnkDistPtr>,
    data: &'a ErtsDistExternalData<'a>,
    flags: u32,
    connection_id: u32,
    heap_size: isize,
    attab: &'a ErtsAtomTranslationTable,
}

impl<'a> DistExtCopy<'a> {
    /// `erts_make_dist_ext_copy(edep, new_edep)`: `sys_memcpy` of the fields, `heap_size`
    /// included since the copy holds the same bytes; the copy takes a reference on `dep`
    /// (`erts_ref_dist_entry`) and its data keeps the bytes (`erts_dist_ext_frag`).
    // Port of erts/emulator/beam/external.c (erts_make_dist_ext_copy), OTP-29.1.1.
    pub fn new(edep: &'a ErtsDistExternal<'_>) -> Self {
        Self {
            dep: edep.dep().map(DistEntryRef::retain),
            mld: edep.mld,
            data: edep.data(),
            flags: edep.flags(),
            connection_id: edep.connection_id,
            heap_size: edep.heap_size(),
            attab: &edep.attab,
        }
    }

    /// `erts_dist_ext_size(edep)` of the descriptor copied: the words its destination
    /// reserves.
    // Port of erts/emulator/beam/external.c (erts_dist_ext_size), OTP-29.1.1.
    pub fn words(&self) -> Option<usize> {
        dist_ext_words(self.attab.size(), self.data.frag_id)
    }
}

/// A copy of `ErtsDistExternal` as `erts_get_dist_ext` finds it in a heap fragment: `attab`
/// holds only `attab.size` atoms, and its `data[]` slots follow them, 8-byte aligned.
#[repr(C)]
pub struct ExternalHeader<A: ?Sized = [MaybeUninit<Atom>]> {
    edep: ErtsDistExternal<'static, A>,
}

impl<A: ?Sized> Drop for ExternalHeader<A> {
    /// `erts_free_dist_ext_copy`: `erts_deref_dist_entry(edep->dep)` and
    /// `erts_bin_release(edep->data[i].binp)` of every slot holding one.
    // Port of erts/emulator/beam/external.c (erts_free_dist_ext_copy), OTP-29.1.1.
    fn drop(&mut self) {
        if let Some(dep) = self.edep.dep {
            crate::raw::deref_dist_entry(dep);
        }
        let data = data_array_mut(self.edep.data);
        let frags = usize::from_ne_bytes(data[0].frag_id.to_ne_bytes());
        for slot in &mut data[..frags] {
            slot.release_binary();
        }
    }
}

impl ExternalHeader {
    /// `erts_make_dist_ext_copy(edep, destination)`: write the copy `copy` into the
    /// uninitialized area at `destination`, `attab` truncated to its size, followed by its
    /// `data[]`: `data[0].frag_id` slots zeroed, then `data[0]` stored
    /// (`erts_dist_ext_frag`).
    ///
    /// # Safety
    /// `destination` is the aligned, uninitialized start of [`DistExtCopy::words`] words
    /// inside a heap fragment that then owns the descriptor.
    // Port of erts/emulator/beam/external.c (erts_make_dist_ext_copy, dist_ext_size),
    // OTP-29.1.1.
    pub unsafe fn place(
        destination: NonNull<u64>,
        copy: DistExtCopy<'_>,
    ) -> NonNull<ExternalHeader> {
        let size = copy.attab.size();
        let slots = usize::try_from(copy.data.frag_id).expect("a reserved data[] size");
        assert!(slots >= 1, "a copy has data[0]");
        let tail = destination
            .as_ptr()
            .wrapping_byte_add(dist_ext_prefix_bytes(size))
            .cast::<ErtsDistExternalData<'static>>();
        let header = ptr::slice_from_raw_parts_mut(destination.as_ptr().cast::<Atom>(), size)
            as *mut ExternalHeader;
        // SAFETY: the caller reserved the first data slot in the destination.
        unsafe { tail.write(copy.data.frag()) };
        for index in 1..slots {
            // SAFETY: the caller reserved every remaining data slot in the destination.
            unsafe {
                tail.wrapping_add(index)
                    .write(ErtsDistExternalData::zeroed())
            };
        }
        // SAFETY: the caller reserved the aligned descriptor including its trailing atoms.
        let edep = unsafe { &raw mut (*header).edep };
        let data = ptr::slice_from_raw_parts_mut(tail, slots);
        // SAFETY: tail comes from the live descriptor allocation and cannot be null.
        let data = unsafe { NonNull::new_unchecked(data) };
        macro_rules! write_field {
            ($base:expr, $field:ident, $value:expr) => {{
                // SAFETY: the caller reserved this field in the unpublished descriptor.
                let slot = unsafe { &raw mut (*$base).$field };
                // SAFETY: we initialize this field before publishing the descriptor.
                unsafe { slot.write($value) };
            }};
        }
        write_field!(edep, dep, copy.dep.map(DistEntryRef::into_head));
        write_field!(edep, data, data);
        write_field!(edep, data_owner, std::marker::PhantomData);
        write_field!(edep, flags, copy.flags);
        write_field!(edep, connection_id, copy.connection_id);
        write_field!(edep, heap_size, copy.heap_size);
        write_field!(edep, mld, copy.mld);
        // SAFETY: the descriptor contains the translation table at this field.
        let attab = unsafe { &raw mut (*edep).attab };
        write_field!(attab, size, copy.attab.size);
        // SAFETY: the table's trailing atoms are part of the reserved allocation.
        let atoms = unsafe { &raw mut (*attab).atom }.cast::<Atom>();
        // SAFETY: source atoms are initialized and the distinct destination has room for all.
        unsafe { atoms.copy_from_nonoverlapping(copy.attab.atoms().as_ptr(), size) };
        // SAFETY: header is derived from the caller's non-null destination.
        unsafe { NonNull::new_unchecked(header) }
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

    /// `erts_dist_ext_frag(ede_datap, edep)`: store the continuation `ede_datap` at
    /// `data[data[0].frag_id - ede_datap->frag_id]`, over the same bytes (`binp` counted
    /// again, or a new Binary for a NULL `binp`). `false` for a `frag_id` outside the slots:
    /// erts writes there unchecked.
    // Port of erts/emulator/beam/external.c (erts_dist_ext_frag), OTP-29.1.1.
    pub fn erts_dist_ext_frag(&mut self, ede_datap: &ErtsDistExternalData<'_>) -> bool {
        let data = data_array_mut(self.edep.data);
        let Some(index) = data[0]
            .frag_id
            .checked_sub(ede_datap.frag_id)
            .and_then(|index| usize::try_from(index).ok())
            .filter(|&index| index < data.len())
        else {
            return false;
        };
        // `heap_size` sizes the bytes of `data[0]` (the control message of a sequence); only
        // a store over `data[0]` changes them.
        if index == 0 {
            self.edep.heap_size = -1;
        }
        let mut previous = std::mem::replace(&mut data[index], ede_datap.frag());
        previous.release_binary();
        true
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
/// words of the fragment at `header`, which reserved [`DistExtCopy::words`] for it. The fragment's owner then owns the descriptor and frees it with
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
    let words = copy.words().expect("descriptor size");
    assert!(
        free >= skip + words,
        "the fragment reserves the descriptor's words"
    );
    // SAFETY: the reserved words after `used_size + skip` are uninitialized and inside the
    // fragment.
    unsafe { ExternalHeader::place(dist_ext_ptr_at(header, skip), copy) };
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
    // SAFETY: the caller identifies an initialized descriptor at this offset.
    let mut external = unsafe { ExternalHeader::at(dist_ext_ptr_at(header, skip)) };
    // SAFETY: the caller owns the live descriptor exclusively.
    unsafe { external.as_mut() }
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
    // SAFETY: the caller identifies an initialized descriptor at this offset.
    let external = unsafe { ExternalHeader::at(dist_ext_ptr_at(header, skip)) };
    // SAFETY: the caller owns the descriptor and drops it exactly once.
    unsafe { external.as_ptr().drop_in_place() };
}

/// `dist_ext_size` plus the 8-byte alignment of `data[]`: the bytes before the `data[]` slots
/// of a copy whose `attab` holds `attab_size` atoms.
// Port of erts/emulator/beam/external.c (dist_ext_size), OTP-29.1.1.
fn dist_ext_prefix_bytes(attab_size: usize) -> usize {
    (ATOMS_OFFSET + attab_size * size_of::<Atom>()).next_multiple_of(align_of::<u64>())
}

/// `erts_dist_ext_size`: words of the descriptor whose `attab` holds `attab_size` atoms, with
/// `frag_id` `data[]` slots. `None` for a size that cannot be reserved, and for
/// `frag_id == 0`: `erts_make_dist_ext_copy` always writes `data[0]`.
// Port of erts/emulator/beam/external.c (erts_dist_ext_size), OTP-29.1.1.
pub fn dist_ext_words(attab_size: usize, frag_id: u64) -> Option<usize> {
    if attab_size > crate::dist_ext::ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES || frag_id == 0 {
        return None;
    }
    usize::try_from(frag_id)
        .ok()?
        .checked_mul(size_of::<ErtsDistExternalData<'static>>())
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

    /// `mp->data.heap_frag = hfrag` of `erts_queue_dist_message` for a fragmented message:
    /// the buffer becomes the message's data, which owns the descriptor at
    /// `erts_get_dist_ext(hfrag)` from now on.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
    pub fn into_message_data(self) -> MessageData {
        MessageData::heap_frag(self.into_fragment())
    }

    /// Transfer the control heap to an inline-reason exit signal. The external descriptor
    /// is no longer used once the reason has been decoded from the control tuple.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (send_gen_exit_signal: hfrag->next),
    // OTP-29.1.1.
    pub fn into_control_fragment(self) -> NodeFragment {
        let fragment = self.into_fragment();
        free_dist_ext_copy(fragment.header_ptr());
        fragment
    }

    fn into_fragment(self) -> NodeFragment {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: this owner is suppressed; the buffer and descriptor move together once.
        let fragment = unsafe { ManuallyDrop::take(&mut this.fragment) };
        assert_eq!(
            dist_ext_ptr(fragment.header_ptr()),
            this.edep.cast::<u64>(),
            "the descriptor follows the used words"
        );
        fragment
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
        // SAFETY: this fragment owns the initialized descriptor within its live storage.
        unsafe { self.edep.as_ptr().drop_in_place() };
        // SAFETY: this is the only owner of the fragment, and its descriptor is already dropped.
        unsafe { ManuallyDrop::drop(&mut self.fragment) };
    }
}
