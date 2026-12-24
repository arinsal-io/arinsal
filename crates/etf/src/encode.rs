//! Encoding of [`OwnedTerm`](crate::OwnedTerm) into external term format bytes.
//!
//! Port of the `enc_term` encoding of erts/emulator/beam/external.c, OTP-29.1.1.

use flate2::Compression;

use crate::bigint::BigInt;
use crate::compare::{erl_cmp, flatmap_key_cmp};
use crate::term::OwnedTerm;

/// Options for [`encode`], mirroring `term_to_binary/2`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncodeOptions {
    /// `{compressed, Level}`; `None` is uncompressed. Level 0..=9.
    pub compressed: Option<u8>,
    /// `{minor_version, N}`; default 2 on OTP 29.
    pub minor_version: Option<u8>,
    /// Sort every map by Erlang term order.
    pub deterministic: bool,
}

fn put_atom(out: &mut Vec<u8>, atom: &str, minor: u8) {
    // Port of erts/emulator/beam/external.c:2877 (enc_atom), OTP-29.1.1.
    if minor <= 1 {
        let mut latin1_chars = 0;
        let latin1 = atom.chars().all(|character| {
            latin1_chars += 1;
            character as u32 <= 255
        });
        if latin1 {
            out.push(100);
            out.extend_from_slice(&(latin1_chars as u16).to_be_bytes());
            if latin1_chars == atom.len() {
                out.extend_from_slice(atom.as_bytes());
            } else {
                for character in atom.chars() {
                    out.push(character as u8);
                }
            }
            return;
        }
    }
    let bytes = atom.as_bytes();
    if bytes.len() <= 255 {
        out.extend_from_slice(&[119, bytes.len() as u8]);
    } else {
        out.push(118);
        out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    }
    out.extend_from_slice(bytes);
}

fn put_encoded_atom(
    out: &mut Vec<u8>,
    atom: &str,
    minor: u8,
    atom_refs: Option<&std::collections::HashMap<String, u8>>,
) {
    if let Some(index) = atom_refs.and_then(|refs| refs.get(atom)) {
        out.extend_from_slice(&[82, *index]);
    } else {
        put_atom(out, atom, minor);
    }
}
fn put_big(out: &mut Vec<u8>, n: &BigInt) {
    put_integer_digits(out, n.digits(), n.is_negative());
}
fn put_int(out: &mut Vec<u8>, n: i64) {
    if (0..=255).contains(&n) {
        out.extend_from_slice(&[97, n as u8]);
    } else if let Ok(s) = i32::try_from(n) {
        out.push(98);
        out.extend_from_slice(&s.to_be_bytes());
    } else {
        let digits = [n.unsigned_abs()];
        put_integer_digits(out, &digits, n < 0);
    }
}

fn put_integer_digits(out: &mut Vec<u8>, digits: &[u64], negative: bool) {
    let last = digits[digits.len() - 1];
    let byte_count = (digits.len() - 1) * 8 + (64 - last.leading_zeros() as usize).div_ceil(8);
    if byte_count < 256 {
        out.extend_from_slice(&[110, byte_count as u8]);
    } else {
        out.push(111);
        out.extend_from_slice(&(byte_count as u32).to_be_bytes());
    }
    out.push(u8::from(negative));
    for index in 0..byte_count {
        out.push((digits[index / 8] >> ((index % 8) * 8)) as u8);
    }
}
fn put_old_float(out: &mut Vec<u8>, f: f64) {
    // Port of external.c:3840 and sys/unix/sys_float.c:55, OTP-29.1.1.
    let s = format!("{f:.20e}");
    let (mantissa, exponent) = s.split_once('e').unwrap();
    let exp: i32 = exponent.parse().unwrap();
    let rendered = format!(
        "{mantissa}e{}{:02}",
        if exp < 0 { '-' } else { '+' },
        exp.abs()
    );
    out.push(99);
    out.extend_from_slice(rendered.as_bytes());
    out.resize(out.len() + 31 - rendered.len(), 0);
}

enum Work<'a> {
    Term(&'a OwnedTerm),
    // Port of external.c (enc_term_int), OTP-29.1.1: a tuple array cursor.
    Tuple {
        elements: &'a [OwnedTerm],
        next: usize,
    },
    PatchFun(usize),
}

/// Encode an owned term like OTP 29.1.1 `erlang:term_to_binary/2`.
///
/// `Other` retains opaque `LOCAL_EXT` bytes. For non-deterministic large maps,
/// HAMT vector order is emitted verbatim because erts' internal hash cannot be
/// reconstructed here. Small-map non-atom keys are sorted; atom keys retain
/// their vector order because erts sorts those by atom-table index.
pub fn encode(term: &OwnedTerm, opts: EncodeOptions) -> Vec<u8> {
    encode_with_atom_refs(term, opts, None)
}

fn encode_with_atom_refs(
    term: &OwnedTerm,
    opts: EncodeOptions,
    atom_refs: Option<&std::collections::HashMap<String, u8>>,
) -> Vec<u8> {
    encode_terms_with_atom_refs(&[term], opts, atom_refs)
}

fn encode_terms_with_atom_refs(
    terms: &[&OwnedTerm],
    opts: EncodeOptions,
    atom_refs: Option<&std::collections::HashMap<String, u8>>,
) -> Vec<u8> {
    let mut out = vec![131];
    encode_terms_into(terms, opts, atom_refs, &mut out);
    if let Some(level) = opts.compressed.filter(|n| *n > 0) {
        use std::io::Write;
        let plain = &out[1..];
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), Compression::new(level as u32));
        z.write_all(plain).expect("zlib write");
        let compressed = z.finish().expect("zlib finish");
        // Port of external.c:2276-2300, OTP-29.1.1: a compressed term
        // must be strictly shorter even after its five-byte header.
        if compressed.len() + 5 <= plain.len() {
            let mut result = vec![131, 80];
            result.extend_from_slice(&(plain.len() as u32).to_be_bytes());
            result.extend_from_slice(&compressed);
            return result;
        }
    }
    out
}

pub(super) fn encode_terms_into(
    terms: &[&OwnedTerm],
    opts: EncodeOptions,
    atom_refs: Option<&std::collections::HashMap<String, u8>>,
    out: &mut Vec<u8>,
) {
    let minor = opts.minor_version.unwrap_or(2);
    assert!(minor <= 2, "minor_version must be 0..=2");
    assert!(
        opts.compressed.is_none_or(|n| n <= 9),
        "compression level must be 0..=9"
    );
    let mut work = Vec::with_capacity(terms.len().saturating_sub(1));
    work.extend(terms.iter().skip(1).rev().copied().map(Work::Term));
    let mut current = terms.first().copied();
    while let Some(item) = current.take().map(Work::Term).or_else(|| work.pop()) {
        let t = match item {
            Work::Tuple { elements, next } => {
                current = Some(&elements[next]);
                if next + 1 < elements.len() {
                    work.push(Work::Tuple {
                        elements,
                        next: next + 1,
                    });
                }
                continue;
            }
            Work::PatchFun(pos) => {
                // Port of erts/emulator/beam/external.c:3350-3362, OTP-29.1.1.
                // OTP measures from the size field, so the count includes itself.
                let size = (out.len() - pos) as u32;
                out[pos..pos + 4].copy_from_slice(&size.to_be_bytes());
                continue;
            }
            Work::Term(t) => t,
        };
        match t {
            OwnedTerm::Int(n) => put_int(out, *n),
            OwnedTerm::BigInt(n) => put_big(out, n),
            OwnedTerm::Float(f) => {
                if minor == 0 {
                    put_old_float(out, *f);
                } else {
                    out.push(70);
                    out.extend_from_slice(&f.to_bits().to_be_bytes());
                }
            }
            OwnedTerm::Atom(a) => put_encoded_atom(out, a, minor, atom_refs),
            OwnedTerm::Nil => out.push(106),
            OwnedTerm::List { .. } => {
                let mut elems = Vec::new();
                let mut cur = t;
                while let OwnedTerm::List { elems: part, tail } = cur {
                    elems.extend(part.iter());
                    cur = tail;
                }
                if elems.is_empty() {
                    work.push(Work::Term(cur));
                    continue;
                }
                let bytes: Option<Vec<u8>> =
                    if elems.len() <= u16::MAX as usize && matches!(cur, OwnedTerm::Nil) {
                        elems
                            .iter()
                            .map(|x| {
                                if let OwnedTerm::Int(n) = x {
                                    u8::try_from(*n).ok()
                                } else {
                                    None
                                }
                            })
                            .collect()
                    } else {
                        None
                    };
                if let Some(bytes) = bytes {
                    out.push(107);
                    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
                    out.extend_from_slice(&bytes);
                } else {
                    out.push(108);
                    out.extend_from_slice(&(elems.len() as u32).to_be_bytes());
                    work.push(Work::Term(cur));
                    for e in elems.into_iter().rev() {
                        work.push(Work::Term(e));
                    }
                }
            }
            OwnedTerm::Tuple(v) => {
                if v.len() <= 255 {
                    out.extend_from_slice(&[104, v.len() as u8]);
                } else {
                    out.push(105);
                    out.extend_from_slice(&(v.len() as u32).to_be_bytes());
                }
                if !v.is_empty() {
                    current = Some(&v[0]);
                    if v.len() > 1 {
                        work.push(Work::Tuple {
                            elements: v,
                            next: 1,
                        });
                    }
                }
            }
            OwnedTerm::Map(v) => {
                out.push(116);
                out.extend_from_slice(&(v.len() as u32).to_be_bytes());
                let mut pairs: Vec<_> = v.iter().collect();
                if opts.deterministic {
                    pairs.sort_by(|a, b| erl_cmp(&a.0, &b.0));
                } else if v.len() <= 32 {
                    pairs.sort_by(|a, b| flatmap_key_cmp(&a.0, &b.0));
                }
                for (k, val) in pairs.into_iter().rev() {
                    work.push(Work::Term(val));
                    work.push(Work::Term(k));
                }
            }
            OwnedTerm::Binary(b) => {
                out.push(109);
                out.extend_from_slice(&(b.len() as u32).to_be_bytes());
                out.extend_from_slice(b);
            }
            OwnedTerm::BitString { bytes, bits } => {
                out.push(77);
                out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
                out.push(*bits);
                out.extend_from_slice(bytes);
            }
            OwnedTerm::Pid {
                node,
                id,
                serial,
                creation,
            } => {
                out.push(88);
                put_encoded_atom(out, node, minor, atom_refs);
                out.extend_from_slice(&id.to_be_bytes());
                out.extend_from_slice(&serial.to_be_bytes());
                out.extend_from_slice(&creation.to_be_bytes());
            }
            OwnedTerm::Port { node, id, creation } => {
                out.push(120);
                put_encoded_atom(out, node, minor, atom_refs);
                out.extend_from_slice(&id.to_be_bytes());
                out.extend_from_slice(&creation.to_be_bytes());
            }
            OwnedTerm::Ref {
                node,
                creation,
                ids,
            } => {
                out.push(90);
                out.extend_from_slice(&(ids.len() as u16).to_be_bytes());
                put_encoded_atom(out, node, minor, atom_refs);
                out.extend_from_slice(&creation.to_be_bytes());
                for id in ids {
                    out.extend_from_slice(&id.to_be_bytes());
                }
            }
            OwnedTerm::MagicRef(handle) => {
                // Port of erts/emulator/beam/external.c (enc_term, magic reference case),
                // OTP-29.1.1: only the reference numbers are encoded, never the binary.
                out.push(90);
                out.extend_from_slice(&3_u16.to_be_bytes());
                put_encoded_atom(out, "nonode@nohost", minor, atom_refs);
                out.extend_from_slice(&0_u32.to_be_bytes());
                for number in [handle.id as u32, (handle.id >> 32) as u32, u32::MAX] {
                    out.extend_from_slice(&number.to_be_bytes());
                }
            }
            OwnedTerm::Export {
                module,
                function,
                arity,
            } => {
                out.push(113);
                put_encoded_atom(out, module, minor, atom_refs);
                put_encoded_atom(out, function, minor, atom_refs);
                put_int(out, *arity as i64);
            }
            OwnedTerm::Fun {
                arity,
                uniq,
                index,
                module,
                old_index,
                old_uniq,
                pid,
                free_vars,
            } => {
                out.push(112);
                let pos = out.len();
                out.extend_from_slice(&[0; 4]);
                out.push(*arity);
                out.extend_from_slice(uniq);
                out.extend_from_slice(&index.to_be_bytes());
                out.extend_from_slice(&(free_vars.len() as u32).to_be_bytes());
                put_encoded_atom(out, module, minor, atom_refs);
                put_int(out, *old_index as i64);
                put_int(out, *old_uniq as i64);
                work.push(Work::PatchFun(pos));
                for e in free_vars.iter().rev() {
                    work.push(Work::Term(e));
                }
                work.push(Work::Term(pid));
            }
            OwnedTerm::Record {
                exported,
                module,
                name,
                fields,
            } => {
                out.push(67);
                out.extend_from_slice(&(fields.len() as u32).to_be_bytes());
                out.push(u8::from(*exported));
                put_encoded_atom(out, module, minor, atom_refs);
                put_encoded_atom(out, name, minor, atom_refs);
                for (key, _) in fields {
                    put_encoded_atom(out, key, minor, atom_refs);
                }
                for (_, value) in fields.iter().rev() {
                    work.push(Work::Term(value));
                }
            }
            OwnedTerm::Other { tag, raw } => {
                out.push(*tag);
                out.extend_from_slice(raw);
            }
        }
    }
}
