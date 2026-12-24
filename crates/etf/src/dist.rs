//! Distribution packets: the header with its atom cache updates, fragmentation, and the
//! decoding of control messages and payloads.
//!
//! Port of the distribution header handling of erts/emulator/beam/external.c, OTP-29.1.1.

use crate::atom_cache::{AtomCache, AtomCallbacks, AtomIndexFn, AtomTranslationTable, CacheAtom};
use crate::decode::{Reader, parse};
use crate::decoded_size::DecodedSizeWalk;
use crate::encode::{EncodeOptions, encode_terms_into};
use crate::error::{DecodeError, invalid};
use crate::term::OwnedTerm;

/// Distribution header metadata. A continuation carries no atom table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DistributionHeader {
    /// A normal `DIST_HEADER` or the first `DIST_FRAG_HEADER` fragment.
    Start {
        sequence_id: Option<u64>,
        fragment_id: Option<u64>,
        translations: AtomTranslationTable,
    },
    /// A `DIST_FRAG_CONT` fragment.
    Continuation { sequence_id: u64, fragment_id: u64 },
}

/// A decoded distribution packet, including its unparsed ETF payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistributionPacket {
    /// Parsed header and atom translations.
    pub header: DistributionHeader,
    /// ETF bytes after the distribution header.
    pub payload: Vec<u8>,
}

/// Decode one distribution external term using a caller-provided atom cache table.
///
/// `erts_debug:dist_ext_to_term/2` receives the already-expanded table and a
/// regular ETF external-term binary whose `ATOM_CACHE_REF` tags index it.
pub fn decode_dist_ext_with_atom_table(
    atoms: &[OwnedTerm],
    bytes: &[u8],
) -> Result<OwnedTerm, DecodeError> {
    // Port of erts/emulator/beam/external.c:1340 (erts_debug_dist_ext_to_term_2), OTP-29.1.1.
    if atoms.len() > 255 {
        return Err(invalid(0, "too many atom cache references"));
    }
    let mut translations = AtomTranslationTable::default();
    for atom in atoms {
        let OwnedTerm::Atom(value) = atom else {
            return Err(invalid(0, "atom cache entry is not an atom"));
        };
        translations.atoms.push(value.clone());
    }
    let mut reader = Reader { bytes, at: 0 };
    let version = reader.u8()?;
    if version != 131 {
        return Err(DecodeError::BadVersion(version));
    }
    let (term, used) = parse(&bytes[reader.at..], Some(&translations))?;
    if reader.at + used != bytes.len() {
        return Err(DecodeError::Trailing(reader.at + used));
    }
    Ok(term)
}

fn collect_atoms(term: &OwnedTerm, atoms: &mut Vec<String>) {
    let mut work = vec![term];
    while let Some(term) = work.pop() {
        match term {
            OwnedTerm::Atom(atom) => atoms.push(atom.clone()),
            OwnedTerm::List { elems, tail } => {
                work.push(tail);
                work.extend(elems.iter().rev());
            }
            OwnedTerm::Tuple(elems) => work.extend(elems.iter().rev()),
            OwnedTerm::Map(entries) => {
                for (key, value) in entries.iter().rev() {
                    work.push(value);
                    work.push(key);
                }
            }
            OwnedTerm::Pid { node, .. }
            | OwnedTerm::Port { node, .. }
            | OwnedTerm::Ref { node, .. } => atoms.push(node.clone()),
            OwnedTerm::MagicRef(_) => atoms.push("nonode@nohost".to_owned()),
            OwnedTerm::Export {
                module, function, ..
            } => {
                atoms.push(module.clone());
                atoms.push(function.clone());
            }
            OwnedTerm::Fun {
                module,
                pid,
                free_vars,
                ..
            } => {
                atoms.push(module.clone());
                work.extend(free_vars.iter().rev());
                work.push(pid);
            }
            OwnedTerm::Record {
                module,
                name,
                fields,
                ..
            } => {
                atoms.push(module.clone());
                atoms.push(name.clone());
                for (key, value) in fields {
                    atoms.push(key.clone());
                    work.push(value);
                }
            }
            _ => {}
        }
    }
}

/// Encode an ETF term in a distribution header, updating the outgoing atom cache.
///
/// `fragment` selects a first fragment header `(sequence_id, fragment_id)`;
/// continuation fragments are emitted with [`encode_dist_continuation`].
pub fn encode_dist_packet(
    term: &OwnedTerm,
    cache: &mut AtomCache,
    fragment: Option<(u64, u64)>,
) -> Vec<u8> {
    encode_dist_packet_terms(&[term], cache, fragment)
}

/// Encode consecutive terms in one distribution packet with one output buffer.
///
/// This is used for control and payload pairs, which are adjacent ETF terms on
/// the wire rather than a tuple.
pub fn encode_dist_packet_terms(
    terms: &[&OwnedTerm],
    cache: &mut AtomCache,
    fragment: Option<(u64, u64)>,
) -> Vec<u8> {
    encode_dist_packet_terms_impl(terms, cache, fragment, None)
}

/// Encode a distribution packet using the runtime atom indices used by OTP's outgoing cache.
///
/// The callback must return the atom table index for each atom. OTP-29.1.1 selects
/// cache slots as `atom_val(atom) % 2039`; the callback lets the ETF crate retain
/// its owned-string term model while the VM supplies those stable indices.
/// Port of `erts/emulator/beam/external.c` (`atom2cix`, `insert_acache_map`,
/// `get_iix_acache_map`, `erts_finalize_atom_cache_map`, and
/// `erts_encode_ext_dist_header_finalize`), OTP-29.1.1.
pub fn encode_dist_packet_terms_indexed(
    terms: &[&OwnedTerm],
    cache: &mut AtomCache,
    fragment: Option<(u64, u64)>,
    atom_index: impl Fn(&str) -> Option<u32>,
) -> Vec<u8> {
    encode_dist_packet_terms_impl(terms, cache, fragment, Some(&atom_index))
}

fn encode_dist_packet_terms_impl(
    terms: &[&OwnedTerm],
    cache: &mut AtomCache,
    fragment: Option<(u64, u64)>,
    atom_index: Option<AtomIndexFn<'_>>,
) -> Vec<u8> {
    // Port of erts/emulator/beam/external.c:284-346, 390-489, 763-817,
    // OTP-29.1.1. The allocator is local to this library; OTP chooses cache
    // slots from its atom table's internal cache index.
    let mut ordered = Vec::new();
    for term in terms {
        collect_atoms(term, &mut ordered);
    }
    let mut refs = std::collections::HashMap::new();
    let mut updates = Vec::with_capacity(ordered.len());
    let mut long_atoms = false;
    let mut touched = std::collections::HashMap::<usize, (u32, String, u8)>::new();
    for atom in &ordered {
        if let Some(atom_index) = atom_index {
            let Some(index) = atom_index(atom) else {
                continue;
            };
            let slot = index as usize % 2039;
            if let Some((old_index, _, translation_index)) = touched.get(&slot) {
                if *old_index == index {
                    refs.insert(atom.clone(), *translation_index);
                }
                continue;
            }
            if touched.len() == 255 {
                continue;
            }
            let translation_index = touched.len() as u8;
            touched.insert(slot, (index, atom.clone(), translation_index));
            let is_new =
                !matches!(cache.entries[slot], Some(CacheAtom::Indexed(old)) if old == index);
            cache.set_indexed(slot, index);
            refs.insert(atom.clone(), translation_index);
            updates.push((slot, is_new, atom));
            long_atoms |= atom.len() > u8::MAX as usize;
        } else {
            if refs.contains_key(atom) || updates.len() == 255 {
                continue;
            }
            let (slot, is_new) = cache.allocate(atom);
            refs.insert(atom.clone(), updates.len() as u8);
            updates.push((slot, is_new, atom));
            long_atoms |= atom.len() > u8::MAX as usize;
        }
    }

    let mut out = vec![131, if fragment.is_some() { 69 } else { 68 }];
    if let Some((sequence_id, fragment_id)) = fragment {
        out.extend_from_slice(&sequence_id.to_be_bytes());
        out.extend_from_slice(&fragment_id.to_be_bytes());
    }
    out.push(updates.len() as u8);
    if !updates.is_empty() {
        let flag_bytes = (updates.len() + 2) / 2;
        let flags_at = out.len();
        out.resize(out.len() + flag_bytes, 0);
        for (index, (slot, is_new, _)) in updates.iter().enumerate() {
            let nibble = (u8::from(*is_new) << 3) | ((slot >> 8) as u8 & 7);
            out[flags_at + index / 2] |= nibble << ((index % 2) * 4);
        }
        let long_nibble = if long_atoms { 1 } else { 0 };
        out[flags_at + updates.len() / 2] |= long_nibble << ((updates.len() % 2) * 4);
        for (slot, is_new, atom) in updates {
            out.push(slot as u8);
            if is_new {
                if long_atoms {
                    out.extend_from_slice(&(atom.len() as u16).to_be_bytes());
                } else {
                    out.push(atom.len() as u8);
                }
                out.extend_from_slice(atom.as_bytes());
            }
        }
    }
    encode_terms_into(terms, EncodeOptions::default(), Some(&refs), &mut out);
    out
}

/// Encode consecutive terms as normal or 64 KiB fragmented distribution packets.
///
/// The atom cache is updated once for the complete signal, and only the first
/// fragment carries its translation table. Fragment ids descend to one.
/// Port of erts/emulator/beam/external.c:684-704 and :1230-1245,
/// OTP-29.1.1.
pub fn encode_dist_packet_terms_fragmented(
    terms: &[&OwnedTerm],
    cache: &mut AtomCache,
    sequence_id: u64,
    fragment_size: usize,
) -> Result<Vec<Vec<u8>>, DecodeError> {
    encode_dist_packet_terms_fragmented_impl(terms, cache, sequence_id, fragment_size, None)
}

/// Indexed counterpart of [`encode_dist_packet_terms_fragmented`].
pub fn encode_dist_packet_terms_fragmented_indexed(
    terms: &[&OwnedTerm],
    cache: &mut AtomCache,
    sequence_id: u64,
    fragment_size: usize,
    atom_index: impl Fn(&str) -> Option<u32>,
) -> Result<Vec<Vec<u8>>, DecodeError> {
    encode_dist_packet_terms_fragmented_impl(
        terms,
        cache,
        sequence_id,
        fragment_size,
        Some(&atom_index),
    )
}

fn encode_dist_packet_terms_fragmented_impl(
    terms: &[&OwnedTerm],
    cache: &mut AtomCache,
    sequence_id: u64,
    fragment_size: usize,
    atom_index: Option<AtomIndexFn<'_>>,
) -> Result<Vec<Vec<u8>>, DecodeError> {
    if fragment_size == 0 {
        return Err(invalid(0, "zero distribution fragment size"));
    }
    let packet = encode_dist_packet_terms_impl(terms, cache, None, atom_index);
    let payload_start = dist_header_payload_offset(&packet)?;
    let payload_len = packet.len() - payload_start;
    if payload_len <= fragment_size {
        return Ok(vec![packet]);
    }
    let fragment_count = payload_len.div_ceil(fragment_size);
    let mut fragments = Vec::with_capacity(fragment_count);
    let mut first = Vec::with_capacity(18 + payload_start + fragment_size);
    first.extend_from_slice(&[131, 69]);
    first.extend_from_slice(&sequence_id.to_be_bytes());
    first.extend_from_slice(&(fragment_count as u64).to_be_bytes());
    first.extend_from_slice(&packet[2..payload_start]);
    first.extend_from_slice(&packet[payload_start..payload_start + fragment_size]);
    fragments.push(first);
    for (index, payload) in packet[payload_start + fragment_size..]
        .chunks(fragment_size)
        .enumerate()
    {
        let fragment_id = fragment_count - index - 1;
        fragments.push(encode_dist_continuation(
            sequence_id,
            fragment_id as u64,
            payload,
        ));
    }
    Ok(fragments)
}

fn dist_header_payload_offset(packet: &[u8]) -> Result<usize, DecodeError> {
    let mut reader = Reader {
        bytes: packet,
        at: 0,
    };
    if reader.u8()? != 131 || reader.u8()? != 68 {
        return Err(invalid(0, "invalid distribution packet header"));
    }
    let count = reader.u8()? as usize;
    let flag_len = (count + 2) / 2;
    let flags = reader.take(flag_len)?;
    let long_atoms = count > 0 && (flags[count / 2] >> ((count % 2) * 4)) & 1 != 0;
    for index in 0..count {
        let nibble = (flags[index / 2] >> ((index % 2) * 4)) & 0x0f;
        reader.u8()?;
        if nibble & 8 != 0 {
            let len = if long_atoms {
                reader.u16()? as usize
            } else {
                reader.u8()? as usize
            };
            reader.take(len)?;
        }
    }
    Ok(reader.at)
}

/// Encode one `DIST_FRAG_CONT` packet.
pub fn encode_dist_continuation(sequence_id: u64, fragment_id: u64, payload: &[u8]) -> Vec<u8> {
    // Port of erts_encode_ext_dist_header_fragment, external.c:478-489, OTP-29.1.1.
    let mut out = Vec::with_capacity(18 + payload.len());
    out.extend_from_slice(&[131, 70]);
    out.extend_from_slice(&sequence_id.to_be_bytes());
    out.extend_from_slice(&fragment_id.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Decode a distribution header and update the incoming per-connection cache.
pub fn decode_dist_packet(
    bytes: &[u8],
    cache: &mut AtomCache,
) -> Result<DistributionPacket, DecodeError> {
    decode_dist_packet_impl(bytes, Some(cache), None)
}

/// Decode a distribution packet while retaining incoming cache values as atom indices.
///
/// `intern` stores newly received names in the runtime atom table; `atom_name` resolves
/// old cache references without keeping atom strings in the per-connection cache. `cache` is
/// `dep->cache`, absent on a connection without `DFLAG_DIST_HDR_ATOM_CACHE`.
/// Port of `erts/emulator/beam/external.c` distribution-header decode, OTP-29.1.1.
pub fn decode_dist_packet_indexed(
    bytes: &[u8],
    cache: Option<&mut AtomCache>,
    intern: impl Fn(&str) -> Option<u32>,
    atom_name: impl Fn(u32) -> Option<String>,
) -> Result<DistributionPacket, DecodeError> {
    decode_dist_packet_impl(bytes, cache, Some((&intern, &atom_name)))
}

fn decode_dist_packet_impl(
    bytes: &[u8],
    cache: Option<&mut AtomCache>,
    atom_callbacks: Option<AtomCallbacks<'_>>,
) -> Result<DistributionPacket, DecodeError> {
    let (header, at) = decode_dist_header_impl(bytes, cache, atom_callbacks)?;
    Ok(DistributionPacket {
        header,
        payload: bytes[at..].to_vec(),
    })
}

fn decode_dist_header_impl(
    bytes: &[u8],
    cache: Option<&mut AtomCache>,
    atom_callbacks: Option<AtomCallbacks<'_>>,
) -> Result<(DistributionHeader, usize), DecodeError> {
    // Port of erts_prepare_dist_ext, external.c:908-1160, OTP-29.1.1.
    let mut r = Reader { bytes, at: 0 };
    let version = r.u8()?;
    if version != 131 {
        return Err(DecodeError::BadVersion(version));
    }
    let tag = r.u8()?;
    if tag == 70 {
        let sequence_id = r.u64()?;
        let fragment_id = r.u64()?;
        return Ok((
            DistributionHeader::Continuation {
                sequence_id,
                fragment_id,
            },
            r.at,
        ));
    }
    let (sequence_id, fragment_id) = if tag == 69 {
        (Some(r.u64()?), Some(r.u64()?))
    } else if tag == 68 {
        (None, None)
    } else {
        return Err(DecodeError::UnknownTag { tag, offset: 1 });
    };
    let count = r.u8()? as usize;
    if count > 255 {
        return Err(invalid(r.at - 1, "too many atom cache references"));
    }
    let mut table = AtomTranslationTable::default();
    if count > 0 {
        let flag_len = (count + 2) / 2;
        let flags_at = r.at;
        // Atom cache references need the connection's cache (`dep->cache`).
        let cache =
            cache.ok_or_else(|| invalid(flags_at, "atom cache reference without an atom cache"))?;
        let flags = r.take(flag_len)?.to_vec();
        let long_nibble = (flags[count / 2] >> ((count % 2) * 4)) & 0x0f;
        let long_atoms = (long_nibble & 1) != 0;
        for index in 0..count {
            let nibble = (flags[index / 2] >> ((index % 2) * 4)) & 0x0f;
            let segment = (nibble & 7) as usize;
            let is_new = (nibble & 8) != 0;
            let internal = r.u8()? as usize;
            let slot = segment * 256 + internal;
            let atom = if is_new {
                let len = if long_atoms {
                    r.u16()? as usize
                } else {
                    r.u8()? as usize
                };
                let raw = r.take(len)?;
                let atom = std::str::from_utf8(raw)
                    .map_err(|_| invalid(r.at - len, "invalid UTF-8 distribution atom"))?
                    .to_owned();
                if let Some((intern, _)) = atom_callbacks {
                    let index = intern(&atom)
                        .ok_or_else(|| invalid(r.at - len, "could not intern distribution atom"))?;
                    cache.set_indexed(slot, index);
                    table.indices.push(index);
                } else {
                    cache.entries[slot] = Some(CacheAtom::Text(atom.clone()));
                }
                atom
            } else if let Some((_, atom_name)) = atom_callbacks {
                let index = cache
                    .get_indexed(slot)
                    .ok_or_else(|| invalid(flags_at, "reference to empty atom cache slot"))?;
                table.indices.push(index);
                atom_name(index).ok_or_else(|| invalid(flags_at, "cached atom index is invalid"))?
            } else {
                cache
                    .get(slot)
                    .ok_or_else(|| invalid(flags_at, "reference to empty atom cache slot"))?
                    .to_owned()
            };
            table.atoms.push(atom);
        }
    }
    Ok((
        DistributionHeader::Start {
            sequence_id,
            fragment_id,
            translations: table,
        },
        r.at,
    ))
}

/// Decode only the control message of a start packet: the term and the payload offset after
/// it, where the message of a `DOP_*SEND*` operation begins (`edep->data->extp` after
/// `erts_decode_dist_ext` of the control message in dist.c, erts_net_message).
pub fn decode_dist_control(packet: &DistributionPacket) -> Result<(OwnedTerm, usize), DecodeError> {
    let DistributionHeader::Start { translations, .. } = &packet.header else {
        return Err(invalid(1, "continuation fragment has no translation table"));
    };
    let (term, used) = parse(&packet.payload, Some(translations))?;
    if used == 0 {
        return Err(invalid(0, "empty distribution term"));
    }
    Ok((term, used))
}

/// Decode all ETF terms after a start distribution header.
pub fn decode_dist_payload(packet: &DistributionPacket) -> Result<Vec<OwnedTerm>, DecodeError> {
    let DistributionHeader::Start { translations, .. } = &packet.header else {
        return Err(invalid(1, "continuation fragment has no translation table"));
    };
    let mut terms = Vec::new();
    let mut at = 0;
    while at < packet.payload.len() {
        let (term, used) = parse(&packet.payload[at..], Some(translations))?;
        if used == 0 {
            return Err(invalid(at, "empty distribution term"));
        }
        terms.push(term);
        at += used;
    }
    Ok(terms)
}

/// Decode the distribution payload and return each term's decoded heap size in words.
///
/// Port of `erts_decode_dist_ext_size` in `erts/emulator/beam/external.c`, OTP-29.1.1.
pub fn decode_dist_payload_with_sizes(
    packet: &DistributionPacket,
) -> Result<Vec<(OwnedTerm, usize)>, DecodeError> {
    let DistributionHeader::Start { translations, .. } = &packet.header else {
        return Err(invalid(1, "continuation fragment has no translation table"));
    };
    let mut terms = Vec::new();
    let mut at = 0;
    while at < packet.payload.len() {
        let bytes = &packet.payload[at..];
        let mut size_walk = DecodedSizeWalk::new();
        let (Some((heap_words, sized)), _) =
            size_walk.step(bytes, usize::MAX, true, |_| u32::MAX)?
        else {
            return Err(DecodeError::Eof(at));
        };
        let (term, used) = parse(bytes, Some(translations))?;
        if used == 0 || used != sized {
            return Err(invalid(at, "distribution size and decode passes disagree"));
        }
        terms.push((term, heap_words));
        at += used;
    }
    Ok(terms)
}
