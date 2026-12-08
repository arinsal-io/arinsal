//! `ErtsDistExternal`: the still encoded payload of a distribution message, owned by the
//! message data it travels in.
//!
//! Port of erts/emulator/beam/external.h (`ErtsDistExternal`, `ErtsDistExternalData`,
//! `ERTS_DIST_EXT_*`, `erts_get_dist_ext`) and erts/emulator/beam/external.c
//! (`erts_dist_ext_size`, `erts_dist_ext_frag`, `erts_free_dist_ext_copy`), OTP-29.1.1. The
//! decode (`erts_decode_dist_ext_size`, `erts_decode_dist_ext`) is the external term
//! decoder's (`arinsal_external::external_dist`); this module is the data the message layer
//! frees (`erts_cleanup_messages`).

use crate::{Atom, DistEntryHead, OwnedBinaryRef, RefcBinary};
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

pub use crate::raw::dist_ext::{
    DistEntryRef, DistExtCopy, DistExtFragment, ExternalHeader, dist_ext_words,
};

/// `ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES` (external.h): the most atoms one distribution header
/// defines, the size of `ErtsAtomTranslationTable.atom`.
pub const ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES: usize = 255;

/// `ErtsAtomTranslationTable` (external.h): `atom[0..size]` are initialized. On the stack `A`
/// is the full `[_; ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES]` array, left uninitialized as erts
/// leaves it; in a copy (`erts_make_dist_ext_copy`) it is the slice truncated to `size`.
#[repr(C)]
pub struct ErtsAtomTranslationTable<A: ?Sized = [MaybeUninit<Atom>]> {
    pub(crate) size: u32,
    pub(crate) atom: A,
}

impl ErtsAtomTranslationTable<[MaybeUninit<Atom>; ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES]> {
    /// `attab.size = 0`.
    pub const fn new() -> Self {
        Self {
            size: 0,
            atom: [MaybeUninit::uninit(); ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES],
        }
    }
}

impl Default
    for ErtsAtomTranslationTable<[MaybeUninit<Atom>; ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES]>
{
    fn default() -> Self {
        Self::new()
    }
}

impl<A: AsRef<[MaybeUninit<Atom>]> + AsMut<[MaybeUninit<Atom>]> + ?Sized>
    ErtsAtomTranslationTable<A>
{
    /// `attab.size`.
    pub fn size(&self) -> usize {
        self.size as usize
    }

    /// `attab.atom[attab.size++] = atom`; `false` when the table is full.
    pub fn push(&mut self, atom: Atom) -> bool {
        let Some(slot) = self.atom.as_mut().get_mut(self.size as usize) else {
            return false;
        };
        slot.write(atom);
        self.size += 1;
        true
    }

    /// `attab.size = 0`.
    pub fn clear(&mut self) {
        self.size = 0;
    }

    /// `attab.atom[0..attab.size]`.
    pub fn atoms(&self) -> &[Atom] {
        crate::raw::dist_ext::init_atoms(&self.atom.as_ref()[..self.size as usize])
    }
}

/// `ERTS_DIST_EXT_DFLAG_HDR`: the payload follows a distribution header, without a
/// `VERSION_MAGIC` byte.
pub const ERTS_DIST_EXT_DFLAG_HDR: u32 = 0x1;
/// `ERTS_DIST_EXT_ATOM_TRANS_TAB`: `attab` translates `ATOM_CACHE_REF`s.
pub const ERTS_DIST_EXT_ATOM_TRANS_TAB: u32 = 0x2;

/// `VERSION_MAGIC`.
const VERSION_MAGIC: u8 = 131;

/// `ErtsDistExternalData`: the part not yet decoded (`extp`..`ext_endp`) and `binp`, the
/// Binary the bytes lie in. A NULL `binp` (`None`) is the stack `ErtsDistExternal` of
/// `erts_net_message` over the caller's input buffer, which `'a` borrows; a queued copy always
/// has a `binp` (`erts_dist_ext_frag`) and is `'static`.
pub struct ErtsDistExternalData<'a> {
    /// `seq_id`: the sequence of a fragmented signal, `0` for an unfragmented one.
    pub seq_id: u64,
    /// `frag_id`: the fragments left in the sequence, counting this one.
    pub frag_id: u64,
    extp: *const u8,
    ext_endp: *const u8,
    binp: Option<OwnedBinaryRef>,
    input: PhantomData<&'a [u8]>,
}

impl<'a> ErtsDistExternalData<'a> {
    /// `extp = ext`, `ext_endp = ext + size`, `binp`: the Binary `ext` lies in, `None` for the
    /// caller's buffer. `seq_id = 0`, `frag_id = 1`.
    // Port of erts/emulator/beam/external.c (erts_prepare_dist_ext), OTP-29.1.1.
    pub fn new(ext: &'a [u8], binp: Option<OwnedBinaryRef>) -> Self {
        if let Some(binp) = &binp {
            let start = binp.payload_ptr() as usize;
            let len = binp.view().len().unwrap_or(0);
            let at = ext.as_ptr() as usize;
            assert!(
                at >= start && at + ext.len() <= start + len,
                "ext lies in binp"
            );
        }
        let range = ext.as_ptr_range();
        Self {
            seq_id: 0,
            frag_id: 1,
            extp: range.start,
            ext_endp: range.end,
            binp,
            input: PhantomData,
        }
    }

    /// `extp..ext_endp`.
    pub fn ext(&self) -> &[u8] {
        crate::raw::dist_ext::data_ext(self.extp, self.ext_endp)
    }

    /// `extp += n`.
    pub fn advance(&mut self, n: usize) {
        assert!(n <= self.ext().len(), "extp stays within ext_endp");
        self.extp = self.extp.wrapping_add(n);
    }

    /// `binp` and the offset of `extp` in its bytes.
    pub fn binp(&self) -> Option<(&OwnedBinaryRef, usize)> {
        self.binp
            .as_ref()
            .map(|binp| (binp, self.extp as usize - binp.payload_ptr() as usize))
    }

    /// `erts_dist_ext_frag(ede_datap, edep)`: the data a copy keeps, over the same bytes. A
    /// NULL `binp` gets a new Binary holding the bytes not yet decoded; otherwise the copy
    /// counts `binp` again (`erts_refc_inc`).
    // Port of erts/emulator/beam/external.c (erts_dist_ext_frag), OTP-29.1.1.
    pub fn frag(&self) -> ErtsDistExternalData<'static> {
        let (binp, extp) = match &self.binp {
            Some(binp) => (binp.try_clone().expect("a counted binp is live"), self.extp),
            None => {
                let binp = new_binary(&[self.ext()]);
                let extp = binp.payload_ptr();
                (binp, extp)
            }
        };
        ErtsDistExternalData {
            seq_id: self.seq_id,
            frag_id: self.frag_id,
            extp,
            ext_endp: extp.wrapping_add(self.ext().len()),
            binp: Some(binp),
            input: PhantomData,
        }
    }

    /// [`Self::frag`] of data that is not used again: its counted `binp` moves into the copy.
    pub fn into_frag(self) -> ErtsDistExternalData<'static> {
        match self.binp {
            Some(binp) => ErtsDistExternalData {
                seq_id: self.seq_id,
                frag_id: self.frag_id,
                extp: self.extp,
                ext_endp: self.ext_endp,
                binp: Some(binp),
                input: PhantomData,
            },
            None => self.frag(),
        }
    }
}

/// `erts_bin_nrml_alloc(sz)` filled with `parts` in order.
fn new_binary(parts: &[&[u8]]) -> OwnedBinaryRef {
    let size = parts.iter().map(|part| part.len()).sum();
    let mut bin = RefcBinary::new_uninit(size);
    let bytes = bin.bytes_mut_unique().expect("a new Binary is unique");
    let mut pos = 0;
    for part in parts {
        bytes[pos..pos + part.len()].copy_from_slice(part);
        pos += part.len();
    }
    bin.into_reference()
}

/// The byte range a completed `decoded_size` pass accepted, which lets `dec_term` read those
/// bytes without checking them again.
// Port of erts/emulator/beam/external.c (`decoded_size` before `dec_term`), OTP-29.1.1.
#[derive(Clone, Copy)]
pub struct B2tValidation {
    input_ptr: usize,
    input_len: usize,
}

impl B2tValidation {
    /// The pass accepted all of `bytes`.
    pub fn new(bytes: &[u8]) -> Self {
        Self {
            input_ptr: bytes.as_ptr() as usize,
            input_len: bytes.len(),
        }
    }

    /// Whether `bytes` are exactly the accepted ones.
    pub fn covers(self, bytes: &[u8]) -> bool {
        self.input_ptr == bytes.as_ptr() as usize && self.input_len == bytes.len()
    }
}

/// `ErtsDistExternal` (external.h): what `erts_queue_dist_message` attaches to a message whose
/// term is `THE_NON_VALUE` until the receiver decodes it. `attab` is the last field: a copy
/// keeps only `attab.size` atoms (`dist_ext_size`). `'a` is the input buffer and the entry a
/// stack `ErtsDistExternal` borrows; a copy is `'static` and holds one reference on `dep`
/// (`erts_make_dist_ext_copy`, released by `erts_free_dist_ext_copy`).
#[repr(C)]
pub struct ErtsDistExternal<'a, A: ?Sized = [MaybeUninit<Atom>]> {
    /// `dep`: the `DistEntry *` the signal arrived on, NULL for `erts_debug_dist_ext_to_term`.
    pub(crate) dep: Option<NonNull<DistEntryHead>>,
    pub data: ErtsDistExternalData<'a>,
    pub flags: u32,
    pub connection_id: u32,
    /// `heap_size`: the decoded size in words, `-1` until `erts_decode_dist_ext_size` ran.
    pub heap_size: isize,
    /// The bytes the `decoded_size` pass of `erts_decode_dist_ext_size` accepted; written and
    /// read only by the decode of `arinsal_external::external_dist`.
    pub validation: Option<B2tValidation>,
    /// `attab`.
    pub attab: ErtsAtomTranslationTable<A>,
}

/// `ErtsDistExternal` as erts keeps it on the stack: the whole translation table inline.
pub type ErtsDistExternalStack<'a> =
    ErtsDistExternal<'a, [MaybeUninit<Atom>; ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES]>;

impl<'a> ErtsDistExternalStack<'a> {
    /// A stack `ErtsDistExternal` over `data` received on `dep`: `heap_size = -1`, not yet
    /// sized.
    // Port of erts/emulator/beam/external.c (erts_prepare_dist_ext, erts_debug_dist_ext_to_term:
    // the `edep` fields), OTP-29.1.1.
    pub fn new(
        dep: Option<&'a DistEntryHead>,
        data: ErtsDistExternalData<'a>,
        flags: u32,
        connection_id: u32,
        attab: ErtsAtomTranslationTable<[MaybeUninit<Atom>; ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES]>,
    ) -> Self {
        Self {
            dep: dep.map(NonNull::from),
            data,
            flags,
            connection_id,
            heap_size: -1,
            validation: None,
            attab,
        }
    }
}

impl<A: ?Sized> ErtsDistExternal<'_, A> {
    /// `edep->dep`: borrowed by a stack `ErtsDistExternal`, counted by a copy.
    pub fn dep(&self) -> Option<&DistEntryHead> {
        self.dep.map(crate::raw::dist_ext::dep_head)
    }

    /// The bytes not yet decoded (`extp`..`ext_endp`).
    pub fn ext(&self) -> &[u8] {
        self.data.ext()
    }

    /// The term bytes after the optional `VERSION_MAGIC`: with `ERTS_DIST_EXT_DFLAG_HDR` the
    /// payload must not start with it, without it the payload must.
    pub fn term_bytes(&self) -> Option<(usize, &[u8])> {
        let ext = self.ext();
        let first = *ext.first()?;
        if self.flags & ERTS_DIST_EXT_DFLAG_HDR != 0 {
            (first != VERSION_MAGIC).then_some((0, ext))
        } else {
            (first == VERSION_MAGIC).then_some((1, &ext[1..]))
        }
    }

    /// Join the completed fragments into one Binary, releasing theirs, once the receiver
    /// sizes the payload.
    // Port of erts/emulator/beam/external.c (erts_decode_dist_ext_size, payload), OTP-29.1.1.
    pub fn join_payload_fragments(&mut self, fragments: &[Option<ErtsDistExternalData<'static>>]) {
        if fragments.is_empty() {
            return;
        }
        let parts: Vec<&[u8]> = std::iter::once(self.data.ext())
            .chain(fragments.iter().map(|data| {
                data.as_ref()
                    .expect("completed distribution sequence")
                    .ext()
            }))
            .collect();
        let binp = new_binary(&parts);
        let size = binp.view().len().unwrap_or(0);
        let extp = binp.payload_ptr();
        self.data = ErtsDistExternalData {
            seq_id: self.data.seq_id,
            frag_id: self.data.frag_id,
            extp,
            ext_endp: extp.wrapping_add(size),
            binp: Some(binp),
            input: PhantomData,
        };
    }
}
