//! `ErtsDistExternal`: the still encoded payload of a distribution message, and its decode on
//! the receiving side.
//!
//! Port of erts/emulator/beam/external.h (`ErtsDistExternal`, `ErtsDistExternalData`,
//! `ERTS_DIST_EXT_*`) and erts/emulator/beam/external.c (`erts_decode_dist_ext_size`,
//! `erts_decode_dist_ext`, `bad_dist_ext`, `erts_make_dist_ext_copy`, `erts_dist_ext_frag`),
//! OTP-29.1.1.

use crate::node_tables::{DistEntry, raw::retain_dist_ext_entry};
use arinsal_external::external_dec_size::{B2tSizeState, ValidatedBytes, decoded_size};
use arinsal_external::external_dec_term::{DecFlags, dec_term};
use arinsal_term::raw::{HeapSlotPtr, term_from_bits};
use arinsal_term::{HeapReservation, RefcBinary, Term};

pub(crate) use arinsal_term::dist_ext::{
    ERTS_DIST_EXT_ATOM_TRANS_TAB, ERTS_DIST_EXT_DFLAG_HDR, ErtsDistExternal, ErtsDistExternalData,
};

/// `erts_make_dist_ext_copy(edep, new_edep)`: the `ErtsDistExternal` a queued signal carries.
/// Its data keeps the Binary of `edep` (`erts_refc_inc`) or, for a NULL `binp`, a new Binary
/// holding the bytes not yet decoded (`erts_dist_ext_frag`), so a large binary in the payload
/// can reference it when it is decoded (`dec_term`, `BINARY_EXT`).
// Port of erts/emulator/beam/external.c (erts_make_dist_ext_copy, erts_dist_ext_frag),
// OTP-29.1.1.
pub(crate) fn erts_make_dist_ext_copy(edep: &mut ErtsDistExternal<&DistEntry>) -> ErtsDistExternal {
    let dep = retain_dist_ext_entry(edep.dep.expect("distribution input has an entry"));
    let (data, heap_size, validation) = match &edep.data.binp {
        // The bytes stay where `heap_size` and its `decoded_size` walk saw them.
        Some(binp) => (
            ErtsDistExternalData {
                extp: edep.data.extp,
                ext_endp: edep.data.ext_endp,
                binp: Some(binp.clone()),
                input: Box::default(),
            },
            edep.heap_size,
            edep.validation.take(),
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
                None,
            )
        }
    };
    ErtsDistExternal {
        data,
        flags: edep.flags,
        connection_id: edep.connection_id,
        heap_size,
        dep: Some(dep),
        attab: edep.attab.clone(),
        validation,
    }
}

/// `bad_dist_ext`: a payload that does not decode takes the connection down.
// Port of erts/emulator/beam/external.c (bad_dist_ext), OTP-29.1.1.
fn bad_dist_ext(
    runtime: Option<&crate::process::Runtime>,
    edep: &ErtsDistExternal<impl AsRef<DistEntry>>,
) {
    if let (Some(runtime), Some(dep)) = (runtime, edep.dep.as_ref()) {
        let _ = crate::dist::kill_connection(runtime, dep.as_ref(), edep.connection_id);
    }
}

/// `erts_decode_dist_ext_size(edep, kill_connection, payload)`: the heap words the payload
/// decodes to, `-1` when it is malformed (the connection is killed when `kill_connection`).
/// A fragmented payload is joined here on the receiver. The control size pass reads only
/// the first fragment.
// Port of erts/emulator/beam/external.c (erts_decode_dist_ext_size), OTP-29.1.1.
pub(crate) fn erts_decode_dist_ext_size(
    runtime: Option<&crate::process::Runtime>,
    edep: &mut ErtsDistExternal<impl AsRef<DistEntry>>,
    kill_connection: bool,
) -> isize {
    let mut sc = B2tSizeState::default();
    let size = edep.term_bytes().and_then(|(_, bytes)| {
        let mut reds = i64::MAX;
        decoded_size(bytes, &mut sc, &mut reds).ok().flatten()
    });
    edep.validation = sc.validation;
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
    edep: &mut ErtsDistExternal<impl AsRef<DistEntry>>,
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
    edep: &ErtsDistExternal<impl AsRef<DistEntry>>,
) -> Option<(Term, usize)> {
    let (magic, bytes) = edep.term_bytes()?;
    // dec_term reads only a payload `erts_decode_dist_ext_size` accepted.
    let validated = ValidatedBytes::of(edep.validation, bytes)?;
    let mut flags = DecFlags {
        safe: false,
        internal_nc: false,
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
    let ep = dec_term(fac, validated, 0, Some(slot), &mut flags)
        .ok()
        .flatten()?;
    Some((term_from_bits(obj), magic + ep))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_term::Atom;
    use similar_asserts::assert_eq;

    fn edep<Dep>(payload: &[u8], attab: &[Atom], dep: Option<Dep>) -> ErtsDistExternal<Dep> {
        ErtsDistExternal {
            data: ErtsDistExternalData::input(payload.into()),
            flags: ERTS_DIST_EXT_DFLAG_HDR | ERTS_DIST_EXT_ATOM_TRANS_TAB,
            connection_id: 0,
            heap_size: -1,
            dep,
            attab: attab.into(),
            validation: None,
        }
    }

    fn decode(edep: &mut ErtsDistExternal) -> Option<(Term, arinsal_term::message::NodeFragment)> {
        let need = erts_decode_dist_ext_size(None, edep, false);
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
    fn queued_dist_external_retains_entry_until_decode_or_discard() {
        // erl_init.c (early_init): erts_thr_late_init precedes every table lock.
        crate::boot::early_init(1, 1).expect("early_init");
        crate::boot::early_init_thread_topology(1);
        crate::node_tables::erts_init_node_tables();
        crate::node_tables::test_node_tab_delayed_delete(0);
        let sysname = arinsal_term::global_atoms()
            .intern("queued_dist_external@localhost")
            .unwrap();
        for decode_payload in [true, false] {
            let dep = crate::node_tables::find_or_insert_dist_entry_atom(sysname);
            let addr = std::ptr::from_ref(&*dep);
            let mut input = edep(&[97, 7], &[], Some(&*dep));
            let copy = erts_make_dist_ext_copy(&mut input);
            let mut msg =
                crate::process::MessageNode::new_dist_message(Term::atom(sysname), Term::NIL, copy);
            drop(dep);
            let retained = crate::node_tables::find_dist_entry_atom(sysname).unwrap();
            assert_eq!(std::ptr::from_ref(&*retained), addr);
            drop(retained);
            if decode_payload {
                assert!(crate::process::erts_proc_sig_decode_dist(
                    None,
                    msg.as_ptr(),
                    true
                ));
                assert_eq!(msg.message_words_mut().term, Term::small(7).unwrap());
                assert!(crate::node_tables::find_dist_entry_atom(sysname).is_none());
            }
            drop(msg);
            assert!(crate::node_tables::find_dist_entry_atom(sysname).is_none());
        }
    }

    #[test]
    fn fragmented_dist_payload_is_joined_after_control_decode() {
        // erl_init.c (early_init): erts_thr_late_init precedes every table lock.
        crate::boot::early_init(1, 1).expect("early_init");
        crate::boot::early_init_thread_topology(1);
        crate::node_tables::erts_init_node_tables();
        crate::node_tables::test_node_tab_delayed_delete(0);
        let sysname = arinsal_term::global_atoms()
            .intern("fragmented_dist_external@localhost")
            .unwrap();
        let dep = crate::node_tables::find_or_insert_dist_entry_atom(sysname);
        // The first fragment has the control tuple and the first two bytes of a binary.
        let mut external = edep(&[104, 1, 97, 2, 109, 0, 0, 0, 5, 11, 12], &[], Some(&*dep));
        external.data.retain_binary();
        let words = usize::try_from(erts_decode_dist_ext_size(None, &mut external, false)).unwrap();
        let mut sequences = crate::dist::raw::DistSeqTree::default();
        assert!(
            sequences
                .start(9, 2, words, &mut external)
                .unwrap()
                .is_none()
        );
        drop(dep);
        assert!(crate::node_tables::find_dist_entry_atom(sysname).is_some());
        let continuation = ErtsDistExternalData::input(Box::new([13, 14, 15]));
        let crate::dist::DistInput::Fragmented { mut external, .. } = sequences
            .finish_fragment(9, 1, Some(continuation))
            .unwrap()
            .unwrap()
        else {
            panic!("fragmented input");
        };
        let control = crate::dist::raw::decode_control(&mut external, words).unwrap();
        let control = arinsal_term::raw::Tuple::try_from(control).unwrap();
        assert_eq!(control.get(0).and_then(Term::as_small), Some(2));
        external.join_payload_fragments();
        let (payload, _payload_heap) = decode(&mut external).unwrap();
        assert_eq!(
            arinsal_term::to_owned(payload).unwrap(),
            arinsal_etf::OwnedTerm::Binary(vec![11, 12, 13, 14, 15])
        );
        drop(external);
        assert!(crate::node_tables::find_dist_entry_atom(sysname).is_none());
    }

    /// `{ATOM_CACHE_REF 0, 1}` with `attab = [ok]` decodes to `{ok, 1}` and `extp` moves past
    /// the term.
    #[test]
    fn atom_cache_ref_translates_through_attab() {
        arinsal_difftest::start_test_allocators();
        let mut edep = edep(&[104, 2, 82, 0, 97, 1], &[arinsal_term::atoms::OK], None);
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
        assert!(decode(&mut edep(&[82, 1], &[arinsal_term::atoms::OK], None)).is_none());
        assert!(decode(&mut edep(&[131, 97, 1], &[], None)).is_none());
        assert!(decode(&mut edep(&[104, 2, 97], &[], None)).is_none());
    }
}
