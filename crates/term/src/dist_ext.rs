//! `ErtsDistExternal`: the still encoded payload of a distribution message, owned by the
//! message data it travels in.
//!
//! Port of erts/emulator/beam/external.h (`ErtsDistExternal`, `ErtsDistExternalData`,
//! `ERTS_DIST_EXT_*`, `erts_get_dist_ext`) and erts/emulator/beam/external.c
//! (`erts_dist_ext_size`, `erts_dist_ext_frag`, `erts_free_dist_ext_copy`), OTP-29.1.1. The
//! decode (`erts_decode_dist_ext_size`, `erts_decode_dist_ext`) stays with the external term
//! decoder in the VM; this module is the data the message layer frees (`erts_cleanup_messages`).

use crate::{Atom, RefcBinary};

pub use crate::raw::dist_ext::{DistEntryRef, DistExtFragment, ExternalHeader, dist_ext_words};

/// `ERTS_DIST_EXT_DFLAG_HDR`: the payload follows a distribution header, without a
/// `VERSION_MAGIC` byte.
pub const ERTS_DIST_EXT_DFLAG_HDR: u32 = 0x1;
/// `ERTS_DIST_EXT_ATOM_TRANS_TAB`: `attab` translates `ATOM_CACHE_REF`s.
pub const ERTS_DIST_EXT_ATOM_TRANS_TAB: u32 = 0x2;

/// `VERSION_MAGIC`.
const VERSION_MAGIC: u8 = 131;

/// `ErtsDistExternalData`: the bytes and the part not yet decoded (`extp`..`ext_endp`, as
/// offsets into them). `binp` is the Binary the bytes live in; it is NULL (`None`) for an
/// `ErtsDistExternal` on the stack over the input buffer, whose bytes are then `input`. A
/// queued message always has a `binp` (`erts_make_dist_ext_copy`).
pub struct ErtsDistExternalData {
    pub extp: usize,
    pub ext_endp: usize,
    pub binp: Option<RefcBinary>,
    /// The input buffer a NULL `binp` stands for; empty when `binp` is set.
    pub input: Box<[u8]>,
}

impl ErtsDistExternalData {
    /// The stack data over the input buffer `input` (`binp = NULL`).
    pub fn input(input: Box<[u8]>) -> Self {
        Self {
            extp: 0,
            ext_endp: input.len(),
            binp: None,
            input,
        }
    }

    /// The bytes `extp` and `ext_endp` index.
    pub fn bytes(&self) -> &[u8] {
        match &self.binp {
            Some(binp) => binp.bytes(),
            None => &self.input,
        }
    }

    /// Keep a fragment in its own Binary (`erts_dist_ext_frag`).
    pub fn retain_binary(&mut self) {
        if self.binp.is_none() {
            let bytes = &self.input[self.extp..self.ext_endp];
            let mut binp = RefcBinary::new_uninit(bytes.len());
            binp.bytes_mut_unique()
                .expect("a new Binary is unique")
                .copy_from_slice(bytes);
            self.extp = 0;
            self.ext_endp = bytes.len();
            self.binp = Some(binp);
            self.input = Box::default();
        }
    }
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
/// term is `THE_NON_VALUE` until the receiver decodes it.
pub struct ErtsDistExternal<Dep = DistEntryRef> {
    /// `dep`: borrowed during input preparation, counted in a retained copy.
    pub dep: Option<Dep>,
    pub data: ErtsDistExternalData,
    pub flags: u32,
    pub connection_id: u32,
    /// `heap_size`: the decoded size in words, `-1` until `erts_decode_dist_ext_size` ran.
    pub heap_size: isize,
    /// `attab.atom[0..attab.size]`.
    pub attab: Box<[Atom]>,
    /// The bytes the `decoded_size` pass behind `heap_size` accepted.
    pub validation: Option<B2tValidation>,
}

impl<Dep> ErtsDistExternal<Dep> {
    /// The bytes not yet decoded (`extp`..`ext_endp`).
    pub fn ext(&self) -> &[u8] {
        &self.data.bytes()[self.data.extp..self.data.ext_endp]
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

    /// Join the completed fragments once their receiver sizes the payload.
    // Port of erts/emulator/beam/external.c (erts_decode_dist_ext_size), OTP-29.1.1.
    pub fn join_payload_fragments(&mut self, fragments: &[Option<ErtsDistExternalData>]) {
        if fragments.is_empty() {
            return;
        }
        let fragments = fragments
            .iter()
            .map(|data| data.as_ref().expect("completed distribution sequence"));
        let size = self.ext().len()
            + fragments
                .clone()
                .map(|data| data.ext_endp - data.extp)
                .sum::<usize>();
        let mut binp = RefcBinary::new_uninit(size);
        let bytes = binp.bytes_mut_unique().expect("a new Binary is unique");
        let mut pos = 0;
        for data in std::iter::once(&self.data).chain(fragments) {
            let source = &data.bytes()[data.extp..data.ext_endp];
            bytes[pos..pos + source.len()].copy_from_slice(source);
            pos += source.len();
        }
        self.data = ErtsDistExternalData {
            extp: 0,
            ext_endp: size,
            binp: Some(binp),
            input: Box::default(),
        };
    }
}
