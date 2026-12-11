//! Tests of the receive side of external.c's distribution decode
//! (`arinsal_external::external_dist`) with the runtime's entries and message queue.

use crate::node_tables::DistEntry;
use arinsal_external::external_dist::{
    erts_decode_dist_ext, erts_decode_dist_ext_size, erts_make_dist_ext_copy,
};
use arinsal_term::Term;
use arinsal_term::dist_ext::{
    ERTS_DIST_EXT_ATOM_TRANS_TAB, ERTS_DIST_EXT_DFLAG_HDR, ErtsAtomTranslationTable,
    ErtsDistExternal, ErtsDistExternalData, ErtsDistExternalStack,
};
use arinsal_term::{Atom, HeapReservation, RefcBinary};
use similar_asserts::assert_eq;
use std::sync::atomic::Ordering;

fn edep<'a>(
    ede_data: &'a mut ErtsDistExternalData<'a>,
    atoms: &[Atom],
    dep: Option<&'a DistEntry>,
) -> ErtsDistExternalStack<'a> {
    let mut attab = ErtsAtomTranslationTable::new();
    for &atom in atoms {
        assert!(attab.push(atom));
    }
    ErtsDistExternal::new(
        dep.map(|dep| &**dep),
        None,
        ede_data,
        ERTS_DIST_EXT_DFLAG_HDR | ERTS_DIST_EXT_ATOM_TRANS_TAB,
        0,
        attab,
    )
}

fn decode(edep: &mut ErtsDistExternal) -> Option<(Term, arinsal_term::message::NodeFragment)> {
    let need = erts_decode_dist_ext_size(edep, false, true);
    if need < 0 {
        return None;
    }
    let hfrag = arinsal_term::message::NodeFragment::new_message_buffer(need as usize);
    let (term, heap_frags) = hfrag.heap_frag_factory(|factory| {
        let mut fac = HeapReservation::new(factory, need as usize);
        erts_decode_dist_ext(&mut fac, edep, false)
    });
    Some((term?, heap_frags))
}

#[test]
fn dist_external_borrows_binary_until_queued_or_decoded() {
    crate::nif_test_support::start_nif_test_scheduler();
    let mut packet = vec![109, 0, 0, 1, 0];
    packet.extend([42; 256]);
    let mut binary = RefcBinary::new_uninit(packet.len());
    binary.bytes_mut_unique().unwrap().copy_from_slice(&packet);
    let refc = || binary.view().load(2, Ordering::Relaxed).unwrap();
    {
        let mut data = ErtsDistExternalData::new(binary.bytes(), Some(binary.view()));
        let mut input = edep(&mut data, &[], None);
        assert_eq!(refc(), 1);
        let copy = erts_make_dist_ext_copy(&input);
        let message = crate::process::MessageNode::new_dist_message(Term::NIL, Term::NIL, copy);
        assert_eq!(refc(), 2);
        drop(message);
        assert_eq!(refc(), 1);

        let (term, heap) = decode(&mut input).unwrap();
        assert_eq!(refc(), 2);
        assert_eq!(
            arinsal_term::raw::bitstring_br_val(term).unwrap().as_ptr(),
            binary.view().header_ptr().cast_mut(),
        );
        drop(heap);
    }
    assert_eq!(refc(), 1);
}

#[test]
fn queued_dist_external_retains_entry_until_decode_or_discard() {
    crate::nif_test_support::start_nif_test_scheduler();
    crate::node_tables::test_node_tab_delayed_delete(0);
    let sysname = arinsal_term::global_atoms()
        .intern("queued_dist_external@localhost")
        .unwrap();
    for decode_payload in [true, false] {
        let dep = crate::node_tables::find_or_insert_dist_entry(sysname);
        let addr = std::ptr::from_ref(&*dep);
        let mut ede_data = ErtsDistExternalData::new(&[97, 7], None);
        let input = edep(&mut ede_data, &[], Some(&*dep));
        let copy = erts_make_dist_ext_copy(&input);
        let mut msg =
            crate::process::MessageNode::new_dist_message(Term::atom(sysname), Term::NIL, copy);
        drop(dep);
        let retained = crate::node_tables::find_dist_entry(sysname).unwrap();
        assert_eq!(std::ptr::from_ref(&*retained), addr);
        drop(retained);
        if decode_payload {
            assert!(crate::process::erts_proc_sig_decode_dist(
                msg.as_ptr(),
                true
            ));
            assert_eq!(msg.message_words_mut().term, Term::small(7).unwrap());
            crate::nif_test_support::wait_for_thread_progress();
            assert!(crate::node_tables::find_dist_entry(sysname).is_none());
        }
        drop(msg);
        crate::nif_test_support::wait_for_thread_progress();
        assert!(crate::node_tables::find_dist_entry(sysname).is_none());
    }
}

#[test]
fn fragmented_dist_payload_is_joined_after_control_decode() {
    crate::nif_test_support::start_nif_test_scheduler();
    crate::node_tables::test_node_tab_delayed_delete(0);
    let sysname = arinsal_term::global_atoms()
        .intern("fragmented_dist_external@localhost")
        .unwrap();
    let dep = crate::node_tables::find_or_insert_dist_entry(sysname);
    // The first fragment has the control tuple and the first two bytes of a binary.
    let mut ede_data = ErtsDistExternalData::new(&[104, 1, 97, 2, 109, 0, 0, 0, 5, 11, 12], None);
    (ede_data.seq_id, ede_data.frag_id) = (9, 2);
    let mut external = edep(&mut ede_data, &[], Some(&*dep));
    let words = usize::try_from(erts_decode_dist_ext_size(&mut external, false, false)).unwrap();
    let mut sequences = crate::dist::raw::DistSeqTree::default();
    use crate::dist::raw::{DistFragment, DistSeqNode};
    let seq = DistSeqNode::allocate(words, &external).unwrap();
    assert!(sequences.insert(seq));
    assert!(DistSeqNode::copy_first_fragment(seq, &external));
    drop(dep);
    assert!(crate::node_tables::find_dist_entry(sysname).is_some());
    let mut continuation = ErtsDistExternalData::new(&[13, 14, 15], None);
    continuation.seq_id = 9;
    let DistFragment::Complete { mut external, .. } =
        sequences.finish_fragment(&continuation, true)
    else {
        panic!("fragmented input");
    };
    let control = crate::dist::raw::decode_control(&mut external, words).unwrap();
    let control = arinsal_term::raw::Tuple::try_from(control).unwrap();
    assert_eq!(control.get(0).and_then(Term::as_small), Some(2));
    let (payload, _payload_heap) = decode(&mut external).unwrap();
    assert_eq!(
        arinsal_term::to_owned(payload).unwrap(),
        arinsal_etf::OwnedTerm::Binary(vec![11, 12, 13, 14, 15])
    );
    drop(external);
    crate::nif_test_support::wait_for_thread_progress();
    assert!(crate::node_tables::find_dist_entry(sysname).is_none());
}

/// A sequence of three fragments: each continuation goes to `data[3 - frag_id]`
/// (`erts_dist_ext_frag`), one out of order is refused, and the payload size pass joins
/// `data[0..3]` in order (external.c erts_decode_dist_ext_size, `payload`).
#[test]
fn three_fragments_join_in_data_order() {
    crate::nif_test_support::start_nif_test_scheduler();
    crate::node_tables::test_node_tab_delayed_delete(0);
    let sysname = arinsal_term::global_atoms()
        .intern("three_fragments_external@localhost")
        .unwrap();
    let dep = crate::node_tables::find_or_insert_dist_entry(sysname);
    let mut ede_data = ErtsDistExternalData::new(&[104, 1, 97, 2, 109, 0, 0, 0, 6, 1, 2], None);
    (ede_data.seq_id, ede_data.frag_id) = (4, 3);
    let mut external = edep(&mut ede_data, &[], Some(&*dep));
    let words = usize::try_from(erts_decode_dist_ext_size(&mut external, false, false)).unwrap();
    let mut sequences = crate::dist::raw::DistSeqTree::default();
    use crate::dist::raw::{DistFragment, DistSeqNode};
    let seq = DistSeqNode::allocate(words, &external).unwrap();
    assert!(sequences.insert(seq));
    assert!(DistSeqNode::copy_first_fragment(seq, &external));
    drop(dep);
    let mut second = ErtsDistExternalData::new(&[3, 4], None);
    (second.seq_id, second.frag_id) = (4, 2);
    let mut third = ErtsDistExternalData::new(&[5, 6], None);
    third.seq_id = 4;
    // The last fragment before the second: `seq->cnt != ede.data->frag_id`.
    assert!(matches!(
        sequences.finish_fragment(&third, true),
        DistFragment::DataError
    ));
    assert!(matches!(
        sequences.finish_fragment(&second, true),
        DistFragment::Pending
    ));
    let DistFragment::Complete { mut external, .. } = sequences.finish_fragment(&third, true)
    else {
        panic!("fragmented input");
    };
    assert_eq!(external.data_array().len(), 3);
    let control = crate::dist::raw::decode_control(&mut external, words).unwrap();
    let control = arinsal_term::raw::Tuple::try_from(control).unwrap();
    assert_eq!(control.get(0).and_then(Term::as_small), Some(2));
    let (payload, _payload_heap) = decode(&mut external).unwrap();
    assert_eq!(external.data().frag_id, 1);
    assert_eq!(
        arinsal_term::to_owned(payload).unwrap(),
        arinsal_etf::OwnedTerm::Binary(vec![1, 2, 3, 4, 5, 6])
    );
    drop(external);
    drop(sequences);
    crate::nif_test_support::wait_for_thread_progress();
    assert!(crate::node_tables::find_dist_entry(sysname).is_none());
}

/// `{ATOM_CACHE_REF 0, 1}` with `attab = [ok]` decodes to `{ok, 1}` and `extp` moves past
/// the term.
#[test]
fn atom_cache_ref_translates_through_attab() {
    crate::boot::test_init_atoms();
    let mut ede_data = ErtsDistExternalData::new(&[104, 2, 82, 0, 97, 1], None);
    let mut edep = edep(&mut ede_data, &[arinsal_term::atoms::OK], None);
    let (term, _hfrag) = decode(&mut edep).expect("decodes");
    let tuple = arinsal_term::to_owned(term).unwrap();
    assert_eq!(
        tuple,
        arinsal_etf::OwnedTerm::Tuple(vec![
            arinsal_etf::OwnedTerm::atom("ok"),
            arinsal_etf::OwnedTerm::Int(1)
        ])
    );
    assert!(edep.ext().is_empty());
}

/// A reference past `attab`, a `VERSION_MAGIC` after a distribution header and a truncated
/// term do not decode (erts_decode_dist_ext_size / dec_atom errors).
#[test]
fn bad_payloads_do_not_decode() {
    crate::boot::test_init_atoms();
    assert!(
        decode(&mut edep(
            &mut ErtsDistExternalData::new(&[82, 1], None),
            &[arinsal_term::atoms::OK],
            None
        ))
        .is_none()
    );
    assert!(
        decode(&mut edep(
            &mut ErtsDistExternalData::new(&[131, 97, 1], None),
            &[],
            None
        ))
        .is_none()
    );
    assert!(
        decode(&mut edep(
            &mut ErtsDistExternalData::new(&[104, 2, 97], None),
            &[],
            None
        ))
        .is_none()
    );
}
