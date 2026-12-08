//! The decode of a distribution signal's still encoded payload on the receiving side.
//!
//! Port of erts/emulator/beam/external.c (`erts_decode_dist_ext_size`, `erts_decode_dist_ext`,
//! `bad_dist_ext`, `erts_make_dist_ext_copy`), OTP-29.1.1. The descriptor itself
//! (`ErtsDistExternal`, `erts_dist_ext_frag`, `erts_free_dist_ext_copy`) is the message
//! layer's, in `arinsal_term::dist_ext`.

use crate::external_dec_size::{B2tSizeState, ValidatedBytes, decoded_size};
use crate::external_dec_term::{DecFlags, WordPtr, dec_term};
use crate::raw::{erts_kill_dist_connection, erts_send_warning_to_logger_nogl};
use arinsal_term::dist_ext::{
    B2tValidation, DistEntryRef, DistExtCopy, ERTS_DIST_EXT_ATOM_TRANS_TAB, ErtsDistExternal,
};
use arinsal_term::raw::term_from_bits;
use arinsal_term::{HeapAlloc, HeapReservation, Term};

/// `erts_make_dist_ext_copy(edep, new_edep)`: what the copy a queued signal carries holds,
/// written into its destination by the message allocation ([`DistExtCopy`]). The copy takes a
/// reference on `dep` (`erts_ref_dist_entry`); its data keeps the Binary of `edep`
/// (`erts_refc_inc`) or, for a NULL `binp`, a new Binary holding the bytes not yet decoded
/// (`erts_dist_ext_frag`), so a large binary in the payload can reference it when it is
/// decoded (`dec_term`, `BINARY_EXT`); `attab` is copied truncated to its size.
// Port of erts/emulator/beam/external.c (erts_make_dist_ext_copy, erts_dist_ext_frag),
// OTP-29.1.1.
pub fn erts_make_dist_ext_copy<'e>(edep: &'e ErtsDistExternal<'_>) -> DistExtCopy<'e> {
    let data = edep.data.frag();
    // `sys_memcpy` of `heap_size`: the copy holds the same bytes, so what the `decoded_size`
    // pass behind `heap_size` accepted stays accepted where the copy keeps them.
    let validation = edep.validation.and_then(|validation| {
        let (magic, bytes) = edep.term_bytes()?;
        validation
            .covers(bytes)
            .then(|| B2tValidation::new(&data.ext()[magic..]))
    });
    DistExtCopy {
        dep: edep.dep().map(DistEntryRef::retain),
        data,
        flags: edep.flags,
        connection_id: edep.connection_id,
        heap_size: edep.heap_size,
        validation,
        attab: edep.attab.atoms(),
    }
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
    if edep.flags & ERTS_DIST_EXT_ATOM_TRANS_TAB == 0 || atoms.is_empty() {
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
/// `kill_connection`). The fragments of a fragmented payload are joined by the caller before
/// the payload pass (`ExternalHeader::join_payload_fragments`).
// Port of erts/emulator/beam/external.c (erts_decode_dist_ext_size), OTP-29.1.1.
pub fn erts_decode_dist_ext_size(edep: &mut ErtsDistExternal<'_>, kill_connection: bool) -> isize {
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
            edep.data.advance(used);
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
    let (magic, bytes) = edep.term_bytes()?;
    // dec_term reads only a payload `erts_decode_dist_ext_size` accepted.
    let validated = ValidatedBytes::of(edep.validation, bytes)?;
    let mut flags = DecFlags {
        safe: false,
        internal_nc: false,
        attab: (edep.flags & ERTS_DIST_EXT_ATOM_TRANS_TAB != 0).then_some(edep.attab.atoms()),
        // `ep` of the term bytes is `extp + magic` in `binp`.
        binp: edep.data.binp().map(|(binp, extp)| (binp, extp + magic)),
    };
    let mut obj: u64 = 0;
    let ep = dec_term(fac, validated, 0, WordPtr::from_word(&mut obj), &mut flags)
        .ok()
        .flatten()?;
    Some((term_from_bits(obj), magic + ep))
}
