//! `erts_prepare_dist_ext`: the distribution header of a received signal, read under the
//! entry lock.
//!
//! Port of erts/emulator/beam/external.c (`erts_prepare_dist_ext`), OTP-29.1.1. It reads
//! `struct dist_entry_` fields under `dep->rwmtx` (`state`, `connection_id`, `dflags`, `cache`,
//! `mld`), which live in the VM's `DistEntry`; the rest of external.c's dist input
//! (`erts_decode_dist_ext_size`, `erts_decode_dist_ext`, `bad_dist_ext`,
//! `erts_make_dist_ext_copy`) is `arinsal_external::external_dist`.

use crate::node_tables::DistEntry;
use arinsal_term::{OwnedBinaryRef, Term};

use arinsal_term::Atom;
pub(crate) use arinsal_term::dist_ext::{
    ERTS_DIST_EXT_ATOM_TRANS_TAB, ERTS_DIST_EXT_DFLAG_HDR, ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES,
    ErtsAtomTranslationTable, ErtsDistExternal, ErtsDistExternalData, ErtsDistExternalStack,
};
use std::mem::MaybeUninit;

/// `VERSION_MAGIC` (external.h).
const VERSION_MAGIC: u8 = 131;
/// `DIST_HEADER` (external.h).
const DIST_HEADER: u8 = b'D';
/// `DIST_FRAG_HEADER` (external.h).
const DIST_FRAG_HEADER: u8 = b'E';
/// `DIST_FRAG_CONT` (external.h).
const DIST_FRAG_CONT: u8 = b'F';
/// `ERTS_DIST_HDR_LONG_ATOMS_FLG` (external.c).
const ERTS_DIST_HDR_LONG_ATOMS_FLG: u8 = 1 << 0;

/// `edep->mld`: the links and monitors of the connection the signal arrived on.
pub(crate) type EdepMld = std::sync::Arc<crate::monitor_link::MonLnkDist>;

/// `ERTS_PREP_DIST_EXT_*` (external.h) with the prepared `ErtsDistExternal` of the two
/// successful results.
pub(crate) enum ErtsPrepDistExt<'a> {
    /// `ERTS_PREP_DIST_EXT_SUCCESS`: an unfragmented signal or the first fragment, with
    /// `edep->mld` (`dep->mld` read under the entry lock).
    Success(ErtsDistExternalStack<'a>, EdepMld),
    /// `ERTS_PREP_DIST_EXT_FRAG_CONT`: a continuation fragment (`attab` empty), with
    /// `edep->mld`.
    FragCont(ErtsDistExternalStack<'a>, EdepMld),
    /// `ERTS_PREP_DIST_EXT_CLOSED`: the connection is gone; the signal is ignored.
    Closed,
    /// `ERTS_PREP_DIST_EXT_FAILED`: the connection has been killed.
    Failed,
}

/// `erts_prepare_dist_ext(edep, ext, size, binp, dep, conn_id, dep->cache)`: check that the
/// signal belongs to the live connection `conn_id`, then parse its distribution header: the
/// fragment ids and the atom translation table (`attab`), updating the input half of the atom
/// cache (`cache->in_arr`) with the atoms the header defines. A malformed header is logged
/// and kills the connection.
// Port of erts/emulator/beam/external.c (erts_prepare_dist_ext), OTP-29.1.1.
pub(crate) fn erts_prepare_dist_ext<'a>(
    ext: &'a [u8],
    binp: Option<OwnedBinaryRef>,
    dep: &'a DistEntry,
    conn_id: u32,
) -> ErtsPrepDistExt<'a> {
    use crate::node_tables::{ConnState, DFLAG_FRAGMENTS};
    use arinsal_external::dist::DFLAG_DIST_HDR_ATOM_CACHE;
    let entry = dep.rlock();
    if !matches!(entry.state, ConnState::Connected | ConnState::Pending)
        || dep.connection_id() != conn_id
    {
        return ErtsPrepDistExt::Closed;
    }
    let dflags = entry.dflags;
    let mut attab = ErtsAtomTranslationTable::new();
    let hdr = dflags & (DFLAG_DIST_HDR_ATOM_CACHE | DFLAG_FRAGMENTS) != 0;
    // Skip PASS_THROUGH.
    let ext = if hdr {
        ext
    } else {
        ext.get(1..).unwrap_or(&[])
    };
    let parsed = if ext.len() < 2 {
        Err(PrepFail::Fail)
    } else if ext[0] != VERSION_MAGIC {
        let text = format!(
            "** Got message from incompatible erlang on channel {}\n",
            dep.channel_no()
        );
        crate::utils::send_error_to_logger_nogl(&text);
        Err(PrepFail::Fail)
    } else {
        entry.with_in_cache(|in_arr| prepare_dist_hdr(ext, dflags, hdr, in_arr, &mut attab))
    };
    match parsed {
        Ok(hdr_ext) => {
            // `edep->mld = dep->mld`, set while the entry is pending or connected.
            let mld = entry
                .mld
                .clone()
                .expect("a pending or connected entry has dep->mld");
            drop(entry);
            let mut flags = if hdr { ERTS_DIST_EXT_DFLAG_HDR } else { 0 };
            if hdr_ext.trans_tab {
                flags |= ERTS_DIST_EXT_ATOM_TRANS_TAB;
            }
            let mut data = ErtsDistExternalData::new(ext, binp);
            data.advance(hdr_ext.extp);
            data.seq_id = hdr_ext.seq_id;
            data.frag_id = hdr_ext.frag_id;
            let edep = ErtsDistExternal::new(Some(dep), data, flags, conn_id, attab);
            if hdr_ext.frag_cont {
                ErtsPrepDistExt::FragCont(edep, mld)
            } else {
                ErtsPrepDistExt::Success(edep, mld)
            }
        }
        Err(fail) => {
            drop(entry);
            if let PrepFail::BadHdr = fail {
                use arinsal_arith::printf_term::erts_printf_t;
                let mut dsbuf = Vec::new();
                erts_printf_t(&mut dsbuf, Term::atom(arinsal_term::this_node().0), -1);
                dsbuf.extend_from_slice(b" got a corrupted distribution header from ");
                erts_printf_t(&mut dsbuf, Term::atom(dep.sysname), -1);
                dsbuf.extend_from_slice(
                    format!(" on distribution channel {}\n", dep.channel_no()).as_bytes(),
                );
                for (ix, byte) in ext.iter().enumerate() {
                    dsbuf.extend_from_slice(if ix == 0 { b"<<" } else { b"," });
                    dsbuf.extend_from_slice(byte.to_string().as_bytes());
                }
                dsbuf.extend_from_slice(b">>");
                crate::utils::erts_send_warning_to_logger_nogl(&String::from_utf8_lossy(&dsbuf));
            }
            crate::dist::erts_kill_dist_connection(dep, conn_id);
            ErtsPrepDistExt::Failed
        }
    }
}

/// The `fail` and `bad_hdr` exits of `erts_prepare_dist_ext`.
enum PrepFail {
    Fail,
    BadHdr,
}

/// What `erts_prepare_dist_ext` sets in `edep` from the header.
struct PreparedHdr {
    frag_cont: bool,
    trans_tab: bool,
    extp: usize,
    seq_id: u64,
    frag_id: u64,
}

/// The header part of `erts_prepare_dist_ext` after the `VERSION_MAGIC` check, under the
/// entry lock (`cache` is `dep->cache`).
// Port of erts/emulator/beam/external.c (erts_prepare_dist_ext), OTP-29.1.1.
fn prepare_dist_hdr(
    ext: &[u8],
    dflags: u64,
    hdr: bool,
    in_arr: Option<&mut [Term; crate::node_tables::ERTS_ATOM_CACHE_SIZE]>,
    attab: &mut ErtsAtomTranslationTable<[MaybeUninit<Atom>; ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES]>,
) -> Result<PreparedHdr, PrepFail> {
    use crate::node_tables::{DFLAG_FRAGMENTS, ERTS_ATOM_CACHE_SIZE};
    let end = ext.len();
    // CHKSIZE(SZ).
    let chk = |ep: usize, sz: usize| {
        if sz > end - ep {
            Err(PrepFail::BadHdr)
        } else {
            Ok(())
        }
    };
    let int64 = |at: usize| -> Result<u64, PrepFail> {
        let bytes = ext.get(at..at + 8).ok_or(PrepFail::BadHdr)?;
        Ok(u64::from_be_bytes(bytes.try_into().expect("eight bytes")))
    };
    let mut prepared = PreparedHdr {
        frag_cont: false,
        trans_tab: false,
        extp: 0,
        seq_id: 0,
        frag_id: 1,
    };
    match ext[1] {
        DIST_HEADER | DIST_FRAG_HEADER => {}
        DIST_FRAG_CONT => {
            if dflags & DFLAG_FRAGMENTS == 0 {
                return Err(PrepFail::BadHdr);
            }
            prepared.frag_cont = true;
            prepared.extp = 1 + 1 + 8 + 8;
            prepared.seq_id = int64(2)?;
            prepared.frag_id = int64(2 + 8)?;
            return Ok(prepared);
        }
        _ if hdr => return Err(PrepFail::BadHdr),
        _ => return Ok(prepared),
    }
    if !hdr {
        return Err(PrepFail::BadHdr);
    }
    let mut ep = 0;
    if ext[1] == DIST_FRAG_HEADER {
        if dflags & DFLAG_FRAGMENTS == 0 {
            return Err(PrepFail::BadHdr);
        }
        prepared.seq_id = int64(2)?;
        prepared.frag_id = int64(2 + 8)?;
        ep += 16;
    }
    chk(ep, 1 + 1 + 1)?;
    ep += 2;
    let no_atoms = usize::from(ext[ep]);
    if no_atoms > ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES {
        return Err(PrepFail::BadHdr);
    }
    ep += 1;
    if no_atoms > 0 {
        // ERTS_DIST_HDR_ATOM_CACHE_FLAG_BYTES / _BYTE_IX / _BIT_IX.
        let flgs_size = (no_atoms >> 1) + 1;
        chk(ep, flgs_size)?;
        let flgs_buf = &ext[ep..ep + flgs_size];
        ep += flgs_size;
        let long_atoms =
            flgs_buf[no_atoms >> 1] & (ERTS_DIST_HDR_LONG_ATOMS_FLG << ((no_atoms << 2) & 7)) != 0;
        // A header with atoms reads `dep->cache`, which exists with DFLAG_DIST_HDR_ATOM_CACHE.
        let in_arr = in_arr.ok_or(PrepFail::BadHdr)?;
        prepared.trans_tab = true;
        for tix in 0..no_atoms {
            let flgs = (flgs_buf[tix >> 1] >> ((tix << 2) & 7)) & 0xf;
            chk(ep, 1)?;
            let cix = (usize::from(flgs & 7) << 8) + usize::from(ext[ep]);
            if cix >= ERTS_ATOM_CACHE_SIZE {
                return Err(PrepFail::BadHdr);
            }
            ep += 1;
            let atom = if flgs & 8 == 0 {
                // Atom already cached.
                in_arr[cix].as_atom().ok_or(PrepFail::BadHdr)?
            } else {
                // New cached atom.
                let len = if long_atoms {
                    chk(ep, 2)?;
                    ep += 2;
                    usize::from(u16::from_be_bytes([ext[ep - 2], ext[ep - 1]]))
                } else {
                    chk(ep, 1)?;
                    ep += 1;
                    usize::from(ext[ep - 1])
                };
                chk(ep, len)?;
                let atom = arinsal_term::global_atoms()
                    .put(&ext[ep..ep + len], arinsal_term::AtomEncoding::Utf8, false)
                    .map_err(|_| PrepFail::BadHdr)?;
                ep += len;
                in_arr[cix] = Term::atom(atom);
                atom
            };
            let pushed = attab.push(atom);
            debug_assert!(pushed, "no_atoms <= ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES");
        }
    }
    prepared.extp = ep;
    Ok(prepared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_external::external_dist::{
        erts_decode_dist_ext, erts_decode_dist_ext_size, erts_make_dist_ext_copy,
    };
    use arinsal_term::{Atom, HeapReservation};
    use similar_asserts::assert_eq;

    fn edep<'a>(
        payload: &'a [u8],
        atoms: &[Atom],
        dep: Option<&'a DistEntry>,
    ) -> ErtsDistExternalStack<'a> {
        let mut attab = ErtsAtomTranslationTable::new();
        for &atom in atoms {
            assert!(attab.push(atom));
        }
        ErtsDistExternal::new(
            dep.map(|dep| &**dep),
            ErtsDistExternalData::new(payload, None),
            ERTS_DIST_EXT_DFLAG_HDR | ERTS_DIST_EXT_ATOM_TRANS_TAB,
            0,
            attab,
        )
    }

    fn decode(edep: &mut ErtsDistExternal) -> Option<(Term, arinsal_term::message::NodeFragment)> {
        let need = erts_decode_dist_ext_size(edep, false);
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
    fn queued_dist_external_retains_entry_until_decode_or_discard() {
        crate::nif_test_support::start_nif_test_scheduler();
        crate::node_tables::test_node_tab_delayed_delete(0);
        let sysname = arinsal_term::global_atoms()
            .intern("queued_dist_external@localhost")
            .unwrap();
        for decode_payload in [true, false] {
            let dep = crate::node_tables::find_or_insert_dist_entry(sysname);
            let addr = std::ptr::from_ref(&*dep);
            let input = edep(&[97, 7], &[], Some(&*dep));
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
        let mut external = edep(&[104, 1, 97, 2, 109, 0, 0, 0, 5, 11, 12], &[], Some(&*dep));
        let words = usize::try_from(erts_decode_dist_ext_size(&mut external, false)).unwrap();
        let mut sequences = crate::dist::raw::DistSeqTree::default();
        assert!(sequences.start(9, 2, words, &external).unwrap().is_none());
        drop(dep);
        assert!(crate::node_tables::find_dist_entry(sysname).is_some());
        let continuation = ErtsDistExternalData::new(&[13, 14, 15], None);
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
        crate::nif_test_support::wait_for_thread_progress();
        assert!(crate::node_tables::find_dist_entry(sysname).is_none());
    }

    /// `{ATOM_CACHE_REF 0, 1}` with `attab = [ok]` decodes to `{ok, 1}` and `extp` moves past
    /// the term.
    #[test]
    fn atom_cache_ref_translates_through_attab() {
        crate::boot::test_init_atoms();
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
        assert!(edep.ext().is_empty());
    }

    /// A reference past `attab`, a `VERSION_MAGIC` after a distribution header and a truncated
    /// term do not decode (erts_decode_dist_ext_size / dec_atom errors).
    #[test]
    fn bad_payloads_do_not_decode() {
        crate::boot::test_init_atoms();
        assert!(decode(&mut edep(&[82, 1], &[arinsal_term::atoms::OK], None)).is_none());
        assert!(decode(&mut edep(&[131, 97, 1], &[], None)).is_none());
        assert!(decode(&mut edep(&[104, 2, 97], &[], None)).is_none());
    }
}
