//! The decode of a distribution signal's still encoded payload on the receiving side.
//!
//! Port of erts/emulator/beam/external.c (`erts_prepare_dist_ext`, `erts_decode_dist_ext_size`,
//! `erts_decode_dist_ext`, `bad_dist_ext`, `erts_make_dist_ext_copy`), OTP-29.1.1. The descriptor itself
//! (`ErtsDistExternal`, `erts_dist_ext_frag`, `erts_free_dist_ext_copy`) is the message
//! layer's, in `arinsal_term::dist_ext`.

use crate::dist::{DFLAG_DIST_HDR_ATOM_CACHE, DFLAG_FRAGMENTS};
use crate::external_dec_size::{B2tSizeState, ValidatedBytes, decoded_size};
use crate::external_dec_term::{DecFlags, WordPtr, dec_term};
use crate::raw::{
    erts_kill_dist_connection, erts_send_error_to_logger_nogl, erts_send_warning_to_logger_nogl,
};
use arinsal_term::dist_ext::{
    DistExtCopy, ERTS_DIST_EXT_ATOM_TRANS_TAB, ERTS_DIST_EXT_DFLAG_HDR,
    ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES, ErtsAtomTranslationTable, ErtsDistExternal,
    ErtsDistExternalData, ErtsDistExternalStack,
};
use arinsal_term::raw::term_from_bits;
use arinsal_term::{
    Atom, ConnState, DistEntryHead, ERTS_ATOM_CACHE_SIZE, HeapAlloc, HeapReservation,
    OwnedBinaryRef, RefcBinary, Term,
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

/// `ERTS_PREP_DIST_EXT_*` (external.h) with the prepared `ErtsDistExternal` of the two
/// successful results.
pub enum ErtsPrepDistExt<'a> {
    /// `ERTS_PREP_DIST_EXT_SUCCESS`: an unfragmented signal or the first fragment.
    Success(ErtsDistExternalStack<'a>),
    /// `ERTS_PREP_DIST_EXT_FRAG_CONT`: a continuation fragment (`attab` empty).
    FragCont(ErtsDistExternalStack<'a>),
    /// `ERTS_PREP_DIST_EXT_CLOSED`: the connection is gone; the signal is ignored.
    Closed,
    /// `ERTS_PREP_DIST_EXT_FAILED`: the connection has been killed.
    Failed,
}

/// `erts_prepare_dist_ext(edep, ext, size, binp, dep, conn_id, dep->cache)` with
/// `edep->data = ede_data` (the caller's `ErtsDistExternalData`): check that the
/// signal belongs to the live connection `conn_id`, then parse its distribution header: the
/// fragment ids and the atom translation table (`attab`), updating the input half of the atom
/// cache (`cache->in_arr`) with the atoms the header defines. A malformed header is logged
/// and kills the connection.
// Port of erts/emulator/beam/external.c (erts_prepare_dist_ext), OTP-29.1.1.
pub fn erts_prepare_dist_ext<'a>(
    ede_data: &'a mut ErtsDistExternalData<'a>,
    ext: &'a [u8],
    binp: Option<OwnedBinaryRef>,
    dep: &'a DistEntryHead,
    conn_id: u32,
) -> ErtsPrepDistExt<'a> {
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
        erts_send_error_to_logger_nogl(&text);
        Err(PrepFail::Fail)
    } else {
        entry.with_in_cache(|in_arr| prepare_dist_hdr(ext, dflags, hdr, in_arr, &mut attab))
    };
    match parsed {
        Ok(hdr_ext) => {
            // `edep->mld = dep->mld`, set while the entry is pending or connected.
            let mld = entry.mld.clone();
            debug_assert!(mld.is_some(), "a pending or connected entry has dep->mld");
            drop(entry);
            let mut flags = if hdr { ERTS_DIST_EXT_DFLAG_HDR } else { 0 };
            if hdr_ext.trans_tab {
                flags |= ERTS_DIST_EXT_ATOM_TRANS_TAB;
            }
            *ede_data = ErtsDistExternalData::new(ext, binp);
            ede_data.advance(hdr_ext.extp);
            ede_data.seq_id = hdr_ext.seq_id;
            ede_data.frag_id = hdr_ext.frag_id;
            let edep = ErtsDistExternal::new(Some(dep), mld, ede_data, flags, conn_id, attab);
            if hdr_ext.frag_cont {
                ErtsPrepDistExt::FragCont(edep)
            } else {
                ErtsPrepDistExt::Success(edep)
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
                erts_send_warning_to_logger_nogl(&String::from_utf8_lossy(&dsbuf));
            }
            erts_kill_dist_connection(dep, conn_id);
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
    in_arr: Option<&mut [Term; ERTS_ATOM_CACHE_SIZE]>,
    attab: &mut ErtsAtomTranslationTable<[MaybeUninit<Atom>; ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES]>,
) -> Result<PreparedHdr, PrepFail> {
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

/// `erts_make_dist_ext_copy(edep, new_edep)`: what the copy a queued signal carries holds,
/// written into its destination by the message allocation ([`DistExtCopy`]). The copy takes a
/// reference on `dep` (`erts_ref_dist_entry`); its data keeps the Binary of `edep`
/// (`erts_refc_inc`) or, for a NULL `binp`, a new Binary holding the bytes not yet decoded
/// (`erts_dist_ext_frag`), so a large binary in the payload can reference it when it is
/// decoded (`dec_term`, `BINARY_EXT`); `attab` is copied truncated to its size.
// Port of erts/emulator/beam/external.c (erts_make_dist_ext_copy, erts_dist_ext_frag),
// OTP-29.1.1.
pub fn erts_make_dist_ext_copy<'e>(edep: &'e ErtsDistExternal<'_>) -> DistExtCopy<'e> {
    DistExtCopy::new(edep)
}

/// `bad_dist_ext`: a payload that does not decode is logged and takes the connection down.
// Port of erts/emulator/beam/external.c (bad_dist_ext), OTP-29.1.1.
fn bad_dist_ext(edep: &ErtsDistExternal<'_>) {
    let Some(dep) = edep.dep() else {
        return;
    };
    let mut dsbuf = Vec::new();
    let (this_sysname, _) = arinsal_term::this_node();
    arinsal_arith::printf_term::erts_printf_t(&mut dsbuf, Term::atom(this_sysname), -1);
    dsbuf.extend_from_slice(b" got a corrupted external term from ");
    arinsal_arith::printf_term::erts_printf_t(&mut dsbuf, Term::atom(dep.sysname), -1);
    dsbuf.extend_from_slice(format!(" on distribution channel {}\n", dep.channel_no()).as_bytes());
    for (ix, byte) in edep.ext().iter().enumerate() {
        dsbuf.extend_from_slice(if ix == 0 { b"<<...," } else { b"," });
        dsbuf.extend_from_slice(byte.to_string().as_bytes());
    }
    dsbuf.extend_from_slice(b">>\n");
    dsbuf.extend_from_slice(b"ATOM_CACHE_REF translations: ");
    let atoms = edep.attab.atoms();
    if edep.flags() & ERTS_DIST_EXT_ATOM_TRANS_TAB == 0 || atoms.is_empty() {
        dsbuf.extend_from_slice(b"none");
    } else {
        let mut delim: &[u8] = b"";
        for (i, &atom) in atoms.iter().enumerate() {
            dsbuf.extend_from_slice(delim);
            dsbuf.extend_from_slice(format!("{i}=").as_bytes());
            arinsal_arith::printf_term::erts_printf_t(&mut dsbuf, Term::atom(atom), -1);
            delim = b", ";
        }
    }
    erts_send_warning_to_logger_nogl(&String::from_utf8_lossy(&dsbuf));
    erts_kill_dist_connection(dep, edep.connection_id);
}

/// `erts_decode_dist_ext_size(edep, kill_connection, payload)`: the heap words of the next
/// term of the payload, `-1` when it is malformed (the connection is killed when
/// `kill_connection`). For the `payload` of a fragmented signal (`data->frag_id > 1`) the
/// fragments `data[0..frag_id]` are first joined into one Binary, theirs released.
// Port of erts/emulator/beam/external.c (erts_decode_dist_ext_size), OTP-29.1.1.
pub fn erts_decode_dist_ext_size(
    edep: &mut ErtsDistExternal<'_>,
    kill_connection: bool,
    payload: bool,
) -> isize {
    if edep.data().frag_id > 1 && payload {
        let frags = usize::try_from(edep.data().frag_id).expect("frag_id slots of the copy");
        let data = &edep.data_array()[..frags];
        let sz = data.iter().map(|data| data.ext().len()).sum();
        let mut bin = RefcBinary::new_uninit(sz);
        let buf = bin.bytes_mut_unique().expect("a new Binary is unique");
        let mut at = 0;
        for data in data {
            let ext = data.ext();
            buf[at..at + ext.len()].copy_from_slice(ext);
            at += ext.len();
        }
        let data = edep.data_array_mut();
        for data in &mut data[..frags] {
            data.release();
        }
        data[0].frag_id = 1;
        data[0].set_binary(bin.into_reference());
    }
    let mut sc = B2tSizeState::default();
    let size = edep.term_bytes().and_then(|(_, bytes)| {
        let mut reds = i64::MAX;
        decoded_size(bytes, &mut sc, &mut reds).ok().flatten()
    });
    match size {
        Some(words) => {
            // The caller's `edep->heap_size = need`, the record that `dec_term` may read the
            // bytes `decoded_size` accepted.
            edep.set_heap_size(words, sc.validation.expect("an accepted size pass"));
            words as isize
        }
        None => {
            if kill_connection {
                bad_dist_ext(edep);
            }
            -1
        }
    }
}

/// `erts_decode_dist_ext(factory, edep, kill_connection)`: decode the next term of the
/// payload on `fac` and advance `extp` past it; `None` (`THE_NON_VALUE`) when it is malformed,
/// the caller undoing the factory (`erts_factory_undo`).
// Port of erts/emulator/beam/external.c (erts_decode_dist_ext), OTP-29.1.1.
pub fn erts_decode_dist_ext<H: HeapAlloc + ?Sized>(
    fac: &mut HeapReservation<'_, H>,
    edep: &mut ErtsDistExternal<'_>,
    kill_connection: bool,
) -> Option<Term> {
    match decode_term(fac, edep) {
        Some((obj, used)) => {
            edep.advance(used);
            Some(obj)
        }
        None => {
            if kill_connection {
                bad_dist_ext(edep);
            }
            None
        }
    }
}

/// `dec_term(edep, factory, ep, &obj, NULL, 0)` over the payload: the term and the bytes
/// consumed, counting the `VERSION_MAGIC`.
fn decode_term<H: HeapAlloc + ?Sized>(
    fac: &mut HeapReservation<'_, H>,
    edep: &ErtsDistExternal<'_>,
) -> Option<(Term, usize)> {
    // dec_term reads only a payload `erts_decode_dist_ext_size` accepted.
    let (magic, bytes) = edep.sized_term_bytes()?;
    let validated = ValidatedBytes::sized(bytes);
    let mut flags = DecFlags {
        safe: false,
        internal_nc: false,
        attab: (edep.flags() & ERTS_DIST_EXT_ATOM_TRANS_TAB != 0).then_some(edep.attab.atoms()),
        // `ep` of the term bytes is `extp + magic` in `binp`.
        binp: edep.data().binp().map(|(binp, extp)| (binp, extp + magic)),
    };
    let mut obj: u64 = 0;
    let ep = dec_term(fac, validated, 0, WordPtr::from_word(&mut obj), &mut flags)
        .ok()
        .flatten()?;
    Some((term_from_bits(obj), magic + ep))
}
