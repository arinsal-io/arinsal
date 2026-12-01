//! `ErtsDistExternal`: the still encoded payload of a distribution message, and its decode on
//! the receiving side.
//!
//! Port of erts/emulator/beam/external.h (`ErtsDistExternal`, `ErtsDistExternalData`,
//! `ERTS_DIST_EXT_*`) and erts/emulator/beam/external.c (`erts_decode_dist_ext_size`,
//! `erts_decode_dist_ext`, `bad_dist_ext`, `erts_make_dist_ext_copy`, `erts_dist_ext_frag`),
//! OTP-29.1.1.

use super::external_dec_size::{B2tSizeState, decoded_size};
use super::external_dec_term::{DecFlags, dec_term};
use arinsal_term::raw::{HeapSlotPtr, term_from_bits};
use arinsal_term::{Atom, HeapReservation, RefcBinary, Term};

/// `ERTS_DIST_EXT_DFLAG_HDR`: the payload follows a distribution header, without a
/// `VERSION_MAGIC` byte.
pub(crate) const ERTS_DIST_EXT_DFLAG_HDR: u32 = 0x1;
/// `ERTS_DIST_EXT_ATOM_TRANS_TAB`: `attab` translates `ATOM_CACHE_REF`s.
pub(crate) const ERTS_DIST_EXT_ATOM_TRANS_TAB: u32 = 0x2;

/// `VERSION_MAGIC`.
const VERSION_MAGIC: u8 = 131;

/// `ErtsDistExternalData`: the bytes and the part not yet decoded (`extp`..`ext_endp`, as
/// offsets into them). `binp` is the Binary the bytes live in; it is NULL (`None`) for an
/// `ErtsDistExternal` on the stack over the input buffer, whose bytes are then `input`. A
/// queued message always has a `binp` (`erts_make_dist_ext_copy`).
pub(crate) struct ErtsDistExternalData {
    pub(crate) extp: usize,
    pub(crate) ext_endp: usize,
    pub(crate) binp: Option<RefcBinary>,
    /// The input buffer a NULL `binp` stands for; empty when `binp` is set.
    pub(crate) input: Box<[u8]>,
}

impl ErtsDistExternalData {
    /// The stack data over the input buffer `input` (`binp = NULL`).
    pub(crate) fn input(input: Box<[u8]>) -> Self {
        Self {
            extp: 0,
            ext_endp: input.len(),
            binp: None,
            input,
        }
    }

    fn bytes(&self) -> &[u8] {
        match &self.binp {
            Some(binp) => binp.bytes(),
            None => &self.input,
        }
    }

    /// Keep a fragment in its own Binary (`erts_dist_ext_frag`).
    pub(crate) fn retain_binary(&mut self) {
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

/// `ErtsDistExternal` (external.h): what `erts_queue_dist_message` attaches to a message whose
/// term is `THE_NON_VALUE` until the receiver decodes it.
pub(crate) struct ErtsDistExternal {
    pub(crate) data: ErtsDistExternalData,
    /// The remaining `ErtsDistExternalData` entries after the first packet.
    pub(crate) fragments: Vec<ErtsDistExternalData>,
    pub(crate) flags: u32,
    pub(crate) connection_id: u32,
    /// `heap_size`: the decoded size in words, `-1` until `erts_decode_dist_ext_size` ran.
    pub(crate) heap_size: isize,
    /// `dep->sysname`.
    pub(crate) dep: Atom,
    /// `attab.atom[0..attab.size]`.
    pub(crate) attab: Box<[Atom]>,
    /// The completed `decoded_size` walk behind `heap_size`, which lets `dec_term` read the
    /// bytes it checked without walking them again.
    pub(crate) size_state: B2tSizeState,
}

impl ErtsDistExternal {
    /// The bytes not yet decoded (`extp`..`ext_endp`).
    fn ext(&self) -> &[u8] {
        &self.data.bytes()[self.data.extp..self.data.ext_endp]
    }

    /// The term bytes after the optional `VERSION_MAGIC`: with `ERTS_DIST_EXT_DFLAG_HDR` the
    /// payload must not start with it, without it the payload must.
    fn term_bytes(&self) -> Option<(usize, &[u8])> {
        let ext = self.ext();
        let first = *ext.first()?;
        if self.flags & ERTS_DIST_EXT_DFLAG_HDR != 0 {
            (first != VERSION_MAGIC).then_some((0, ext))
        } else {
            (first == VERSION_MAGIC).then_some((1, &ext[1..]))
        }
    }

    // Port of erts/emulator/beam/external.c (erts_decode_dist_ext_size), OTP-29.1.1.
    fn join_payload_fragments(&mut self) {
        if self.fragments.is_empty() {
            return;
        }
        let size = self.ext().len()
            + self
                .fragments
                .iter()
                .map(|data| data.ext_endp - data.extp)
                .sum::<usize>();
        let mut binp = RefcBinary::new_uninit(size);
        let bytes = binp.bytes_mut_unique().expect("a new Binary is unique");
        let mut pos = 0;
        for data in std::iter::once(&self.data).chain(&self.fragments) {
            let source = &data.bytes()[data.extp..data.ext_endp];
            bytes[pos..pos + source.len()].copy_from_slice(source);
            pos += source.len();
        }
        self.fragments = Vec::new();
        self.data = ErtsDistExternalData {
            extp: 0,
            ext_endp: size,
            binp: Some(binp),
            input: Box::default(),
        };
    }
}

/// `erts_make_dist_ext_copy(edep, new_edep)`: the `ErtsDistExternal` a queued signal carries.
/// Its data keeps the Binary of `edep` (`erts_refc_inc`) or, for a NULL `binp`, a new Binary
/// holding the bytes not yet decoded (`erts_dist_ext_frag`), so a large binary in the payload
/// can reference it when it is decoded (`dec_term`, `BINARY_EXT`).
// Port of erts/emulator/beam/external.c (erts_make_dist_ext_copy, erts_dist_ext_frag),
// OTP-29.1.1.
pub(crate) fn erts_make_dist_ext_copy(edep: &mut ErtsDistExternal) -> Box<ErtsDistExternal> {
    let (data, heap_size, size_state) = match &edep.data.binp {
        // The bytes stay where `heap_size` and its `decoded_size` walk saw them.
        Some(binp) => (
            ErtsDistExternalData {
                extp: edep.data.extp,
                ext_endp: edep.data.ext_endp,
                binp: Some(binp.clone()),
                input: Box::default(),
            },
            edep.heap_size,
            std::mem::take(&mut edep.size_state),
        ),
        // The bytes move to the new Binary, so they are sized there again.
        None => {
            let ext = edep.ext();
            let mut binp = RefcBinary::new_uninit(ext.len());
            binp.bytes_mut_unique()
                .expect("a new Binary is unique")
                .copy_from_slice(ext);
            (
                ErtsDistExternalData {
                    extp: 0,
                    ext_endp: ext.len(),
                    binp: Some(binp),
                    input: Box::default(),
                },
                -1,
                B2tSizeState::default(),
            )
        }
    };
    Box::new(ErtsDistExternal {
        data,
        fragments: Vec::new(),
        flags: edep.flags,
        connection_id: edep.connection_id,
        heap_size,
        dep: edep.dep,
        attab: edep.attab.clone(),
        size_state,
    })
}

/// `bad_dist_ext`: a payload that does not decode takes the connection down.
// Port of erts/emulator/beam/external.c (bad_dist_ext), OTP-29.1.1.
fn bad_dist_ext(runtime: Option<&crate::process::Runtime>, edep: &ErtsDistExternal) {
    let Some(runtime) = runtime else {
        return;
    };
    if let Some(node) = arinsal_term::global_atoms().text(edep.dep) {
        let _ = crate::dist::kill_connection(runtime, node, edep.connection_id);
    }
}

/// `erts_decode_dist_ext_size(edep, kill_connection, payload)`: the heap words the payload
/// decodes to, `-1` when it is malformed (the connection is killed when `kill_connection`).
/// A fragmented payload is joined here on the receiver. The control size pass reads only
/// the first fragment.
// Port of erts/emulator/beam/external.c (erts_decode_dist_ext_size), OTP-29.1.1.
pub(crate) fn erts_decode_dist_ext_size(
    runtime: Option<&crate::process::Runtime>,
    edep: &mut ErtsDistExternal,
    kill_connection: bool,
    payload: bool,
) -> isize {
    if payload {
        edep.join_payload_fragments();
    }
    let mut sc = B2tSizeState::default();
    let size = edep.term_bytes().and_then(|(_, bytes)| {
        let mut reds = i64::MAX;
        decoded_size(bytes, &mut sc, &mut reds).ok().flatten()
    });
    edep.size_state = sc;
    match size {
        Some(words) => words as isize,
        None => {
            if kill_connection {
                bad_dist_ext(runtime, edep);
            }
            -1
        }
    }
}

/// `erts_decode_dist_ext(factory, edep, kill_connection)`: decode the next term of the
/// payload on `fac` and advance `extp` past it; `None` (`THE_NON_VALUE`) when it is malformed,
/// the caller undoing the factory (`erts_factory_undo`).
// Port of erts/emulator/beam/external.c (erts_decode_dist_ext), OTP-29.1.1.
pub(crate) fn erts_decode_dist_ext<H: arinsal_term::HeapAlloc + ?Sized>(
    runtime: Option<&crate::process::Runtime>,
    fac: &mut HeapReservation<'_, H>,
    edep: &mut ErtsDistExternal,
    kill_connection: bool,
) -> Option<Term> {
    let decoded = decode_term(fac, edep);
    match decoded {
        Some((obj, used)) => {
            edep.data.extp += used;
            Some(obj)
        }
        None => {
            if kill_connection {
                bad_dist_ext(runtime, edep);
            }
            None
        }
    }
}

/// `dec_term(edep, factory, ep, &obj, NULL, 0)` over the payload: the term and the bytes
/// consumed, counting the `VERSION_MAGIC`.
fn decode_term<H: arinsal_term::HeapAlloc + ?Sized>(
    fac: &mut HeapReservation<'_, H>,
    edep: &ErtsDistExternal,
) -> Option<(Term, usize)> {
    let (magic, bytes) = edep.term_bytes()?;
    // dec_term reads only a payload `erts_decode_dist_ext_size` accepted.
    let validated = edep.size_state.validated_bytes(bytes)?;
    let mut flags = DecFlags {
        safe: false,
        internal_nc: false,
        this_node: arinsal_term::this_node(),
        attab: (edep.flags & ERTS_DIST_EXT_ATOM_TRANS_TAB != 0).then_some(&edep.attab[..]),
        // `ep` of the term bytes is `extp + magic` in `binp`.
        binp: edep
            .data
            .binp
            .as_ref()
            .map(|binp| (binp, edep.data.extp + magic)),
    };
    let mut obj: u64 = 0;
    let slot = HeapSlotPtr::from_ptr(&mut obj)?;
    let ep = dec_term(fac, validated, 0, Some(slot), None, &mut flags)
        .ok()
        .flatten()?;
    Some((term_from_bits(obj), magic + ep))
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    fn edep(payload: &[u8], attab: &[Atom]) -> ErtsDistExternal {
        ErtsDistExternal {
            data: ErtsDistExternalData::input(payload.into()),
            fragments: Vec::new(),
            flags: ERTS_DIST_EXT_DFLAG_HDR | ERTS_DIST_EXT_ATOM_TRANS_TAB,
            connection_id: 0,
            heap_size: -1,
            dep: arinsal_term::atoms::NONAME,
            attab: attab.into(),
            size_state: B2tSizeState::default(),
        }
    }

    fn decode(edep: &mut ErtsDistExternal) -> Option<(Term, arinsal_term::message::NodeFragment)> {
        let need = erts_decode_dist_ext_size(None, edep, false, true);
        if need < 0 {
            return None;
        }
        let mut hfrag = arinsal_term::message::NodeFragment::new_message_buffer(need as usize);
        let term = {
            let mut target = hfrag.fragment_mut();
            let mut fac = HeapReservation::new(&mut target, need as usize);
            erts_decode_dist_ext(None, &mut fac, edep, false)?
        };
        Some((term, hfrag))
    }

    #[test]
    fn fragmented_dist_payload_is_joined_after_control_decode() {
        arinsal_difftest::start_test_allocators();
        // The first fragment has the control tuple and the first two bytes of a binary.
        let mut external = edep(&[104, 1, 97, 2, 109, 0, 0, 0, 5, 11, 12], &[]);
        external.data.retain_binary();
        let mut continuation = ErtsDistExternalData::input(Box::new([13, 14, 15]));
        continuation.retain_binary();
        external.fragments.push(continuation);

        let words =
            usize::try_from(erts_decode_dist_ext_size(None, &mut external, false, false)).unwrap();
        let mut ctl = arinsal_term::message::NodeFragment::new_message_buffer(words);
        let mut heap = ctl.fragment_mut();
        let mut factory = HeapReservation::new(&mut heap, words);
        let control = erts_decode_dist_ext(None, &mut factory, &mut external, false).unwrap();
        let control = arinsal_term::raw::Tuple::try_from(control).unwrap();
        assert_eq!(control.get(0).and_then(Term::as_small), Some(2));
        assert_eq!(external.fragments.len(), 1);

        let (payload, _payload_heap) = decode(&mut external).unwrap();
        assert_eq!(
            arinsal_term::to_owned(payload).unwrap(),
            arinsal_etf::OwnedTerm::Binary(vec![11, 12, 13, 14, 15])
        );
        assert!(external.fragments.is_empty());
    }

    /// `{ATOM_CACHE_REF 0, 1}` with `attab = [ok]` decodes to `{ok, 1}` and `extp` moves past
    /// the term.
    #[test]
    fn atom_cache_ref_translates_through_attab() {
        arinsal_difftest::start_test_allocators();
        let mut edep = edep(&[104, 2, 82, 0, 97, 1], &[arinsal_term::atoms::OK]);
        let (term, _hfrag) = decode(&mut edep).expect("decodes");
        let tuple = arinsal_term::to_owned(term).unwrap();
        assert_eq!(
            tuple,
            arinsal_etf::OwnedTerm::Tuple(vec![
                arinsal_etf::OwnedTerm::atom("ok"),
                arinsal_etf::OwnedTerm::Int(1)
            ])
        );
        assert_eq!(edep.data.extp, edep.data.ext_endp);
    }

    /// A reference past `attab`, a `VERSION_MAGIC` after a distribution header and a truncated
    /// term do not decode (erts_decode_dist_ext_size / dec_atom errors).
    #[test]
    fn bad_payloads_do_not_decode() {
        arinsal_difftest::start_test_allocators();
        assert!(decode(&mut edep(&[82, 1], &[arinsal_term::atoms::OK])).is_none());
        assert!(decode(&mut edep(&[131, 97, 1], &[])).is_none());
        assert!(decode(&mut edep(&[104, 2, 97], &[])).is_none());
    }
}
