//! Decoding of external term format bytes into [`OwnedTerm`](crate::OwnedTerm).
//!
//! Port of the `dec_term` decoding of erts/emulator/beam/external.c, OTP-29.1.1.

use std::io::Read;

use crate::atom_cache::AtomTranslationTable;
use crate::bigint::BigInt;
use crate::compare::erl_cmp;
use crate::error::{DecodeError, invalid};
use crate::term::OwnedTerm;

pub(super) struct Reader<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) at: usize,
}
impl<'a> Reader<'a> {
    pub(super) fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if n > self.bytes.len() - self.at {
            return Err(DecodeError::Eof(self.at));
        }
        let start = self.at;
        let end = start + n;
        self.at = end;
        Ok(&self.bytes[start..end])
    }
    pub(super) fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }
    pub(super) fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub(super) fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub(super) fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn atom(&mut self, translations: Option<&AtomTranslationTable>) -> Result<String, DecodeError> {
        let offset = self.at;
        let tag = self.u8()?;
        if tag == 82 {
            let index = self.u8()? as usize;
            return translations
                .and_then(|table| table.get(index))
                .map(str::to_owned)
                .ok_or_else(|| invalid(offset, "atom cache reference outside translation table"));
        }
        let (len, utf8) = match tag {
            100 => (self.u16()? as usize, false),
            115 => (self.u8()? as usize, false),
            118 => (self.u16()? as usize, true),
            119 => (self.u8()? as usize, true),
            _ => return Err(invalid(offset, "expected atom")),
        };
        let b = self.take(len)?;
        let s = if utf8 {
            std::str::from_utf8(b)
                .map_err(|_| invalid(offset, "invalid UTF-8 atom"))?
                .to_owned()
        } else {
            b.iter().map(|&x| char::from(x)).collect()
        };
        if s.chars().count() > 255 {
            return Err(invalid(offset, "atom exceeds 255 characters"));
        }
        Ok(s)
    }
}

enum Kind {
    Tuple,
    List,
    Map,
    Export,
    Fun {
        arity: u8,
        uniq: [u8; 16],
        index: u32,
        free: usize,
    },
    Record {
        exported: bool,
        fields: usize,
    },
    Local {
        start: usize,
    },
}
struct Frame {
    kind: Kind,
    left: usize,
    terms: Vec<OwnedTerm>,
}
impl Frame {
    fn finish(self, bytes: &[u8], end: usize) -> Result<OwnedTerm, DecodeError> {
        let mut v = self.terms;
        Ok(match self.kind {
            Kind::Tuple => OwnedTerm::Tuple(v),
            Kind::List => {
                let tail = v.pop().unwrap();
                if v.is_empty() {
                    tail
                } else {
                    OwnedTerm::List {
                        elems: v,
                        tail: Box::new(tail),
                    }
                }
            }
            Kind::Map => {
                let mut iter = v.into_iter();
                let mut pairs = Vec::new();
                while let (Some(key), Some(value)) = (iter.next(), iter.next()) {
                    pairs.push((key, value));
                }
                let mut keys: Vec<_> = pairs.iter().map(|(key, _)| key).collect();
                keys.sort_by(|a, b| erl_cmp(a, b));
                if keys
                    .windows(2)
                    .any(|pair| erl_cmp(pair[0], pair[1]).is_eq())
                {
                    return Err(invalid(end, "duplicate map key"));
                }
                OwnedTerm::Map(pairs)
            }
            Kind::Export => {
                let mut it = v.into_iter();
                let module = expect_atom(it.next().unwrap(), end)?;
                let function = expect_atom(it.next().unwrap(), end)?;
                let arity = expect_int(it.next().unwrap(), end)?;
                if arity < 0 {
                    return Err(invalid(end, "invalid export arity"));
                }
                OwnedTerm::Export {
                    module,
                    function,
                    arity: arity as u32,
                }
            }
            Kind::Fun {
                arity,
                uniq,
                index,
                free,
            } => {
                let mut it = v.into_iter();
                let module = expect_atom(it.next().unwrap(), end)?;
                let old_index = expect_int(it.next().unwrap(), end)?;
                let old_uniq = expect_int(it.next().unwrap(), end)?;
                if old_index < 0
                    || old_uniq < 0
                    || old_index > u32::MAX as i64
                    || old_uniq > u32::MAX as i64
                {
                    return Err(invalid(end, "invalid fun index"));
                }
                let pid = it.next().unwrap();
                if !matches!(pid, OwnedTerm::Pid { .. }) {
                    return Err(invalid(end, "invalid fun pid"));
                }
                let free_vars: Vec<_> = it.collect();
                debug_assert_eq!(free_vars.len(), free);
                OwnedTerm::Fun {
                    arity,
                    uniq,
                    index,
                    module,
                    old_index: old_index as u32,
                    old_uniq: old_uniq as u32,
                    pid: Box::new(pid),
                    free_vars,
                }
            }
            Kind::Record { exported, fields } => {
                let mut it = v.into_iter();
                let module = expect_atom(it.next().unwrap(), end)?;
                let name = expect_atom(it.next().unwrap(), end)?;
                let mut names = Vec::with_capacity(fields);
                for _ in 0..fields {
                    names.push(expect_atom(it.next().unwrap(), end)?);
                }
                if names.iter().collect::<std::collections::HashSet<_>>().len() != fields {
                    return Err(invalid(end, "duplicate record field"));
                }
                let values: Vec<_> = it.collect();
                OwnedTerm::Record {
                    exported,
                    module,
                    name,
                    fields: names.into_iter().zip(values).collect(),
                }
            }
            Kind::Local { start } => OwnedTerm::Other {
                tag: 121,
                raw: bytes[start..end].to_vec(),
            },
        })
    }
}
fn expect_atom(mut t: OwnedTerm, at: usize) -> Result<String, DecodeError> {
    if let OwnedTerm::Atom(a) = &mut t {
        let a = std::mem::take(a);
        Ok(a)
    } else {
        Err(invalid(at, "expected atom"))
    }
}
fn expect_int(t: OwnedTerm, at: usize) -> Result<i64, DecodeError> {
    if let OwnedTerm::Int(n) = t {
        Ok(n)
    } else {
        Err(invalid(at, "expected integer"))
    }
}

/// Decode a full ETF binary, including the version byte.
pub fn decode(bytes: &[u8]) -> Result<OwnedTerm, DecodeError> {
    let (term, used) = decode_prefix(bytes)?;
    if used != bytes.len() {
        return Err(DecodeError::Trailing(used));
    }
    Ok(term)
}

/// Decode one ETF term and return the number of input bytes consumed.
pub fn decode_prefix(bytes: &[u8]) -> Result<(OwnedTerm, usize), DecodeError> {
    let mut r = Reader { bytes, at: 0 };
    let version = r.u8()?;
    if version != 131 {
        return Err(DecodeError::BadVersion(version));
    }
    if r.bytes.get(r.at) == Some(&80) {
        r.at += 1;
        let size = r.u32()? as usize;
        let mut z = flate2::bufread::ZlibDecoder::new(&bytes[r.at..]);
        let mut plain = Vec::new();
        z.read_to_end(&mut plain)
            .map_err(|e| DecodeError::Zlib(e.to_string()))?;
        if plain.len() != size {
            return Err(invalid(r.at, "wrong uncompressed size"));
        }
        let used = r.at + z.total_in() as usize;
        let (term, consumed) = parse(&plain, None)?;
        if consumed != plain.len() {
            return Err(invalid(r.at, "compressed term has trailing bytes"));
        }
        return Ok((term, used));
    }
    let (term, used) = parse(&bytes[r.at..], None)?;
    Ok((term, used + r.at))
}

pub(super) fn parse(
    bytes: &[u8],
    translations: Option<&AtomTranslationTable>,
) -> Result<(OwnedTerm, usize), DecodeError> {
    let mut r = Reader { bytes, at: 0 };
    let mut stack: Vec<Frame> = Vec::new();
    loop {
        let at = r.at;
        let tag = r.u8()?;
        let term = match tag {
            97 => Some(OwnedTerm::Int(r.u8()? as i64)),
            98 => Some(OwnedTerm::Int(r.u32()? as i32 as i64)),
            99 => {
                let b = r.take(31)?;
                let end = b.iter().position(|x| *x == 0).unwrap_or(31);
                let s =
                    std::str::from_utf8(&b[..end]).map_err(|_| invalid(at, "invalid old float"))?;
                let f: f64 = s.parse().map_err(|_| invalid(at, "invalid old float"))?;
                if !f.is_finite() {
                    return Err(invalid(at, "nonfinite float"));
                }
                Some(OwnedTerm::Float(f))
            }
            70 => {
                let f = f64::from_bits(r.u64()?);
                if !f.is_finite() {
                    return Err(invalid(at, "nonfinite float"));
                }
                Some(OwnedTerm::Float(f))
            }
            100 | 115 | 118 | 119 => {
                r.at -= 1;
                Some(OwnedTerm::Atom(r.atom(translations)?))
            }
            106 => Some(OwnedTerm::Nil),
            104 | 105 => {
                let n = if tag == 104 {
                    r.u8()? as usize
                } else {
                    r.u32()? as usize
                };
                if n == 0 {
                    Some(OwnedTerm::Tuple(Vec::new()))
                } else {
                    check_count(n, r.bytes.len() - r.at, at)?;
                    stack.push(Frame {
                        kind: Kind::Tuple,
                        left: n,
                        // `check_count` bounded `n` by the bytes left.
                        terms: Vec::with_capacity(n),
                    });
                    None
                }
            }
            107 => {
                let n = r.u16()? as usize;
                let b = r.take(n)?;
                if n == 0 {
                    Some(OwnedTerm::Nil)
                } else {
                    Some(OwnedTerm::list(
                        b.iter().map(|&x| OwnedTerm::Int(x as i64)).collect(),
                    ))
                }
            }
            108 => {
                let n = r.u32()? as usize;
                check_count(n + 1, r.bytes.len() - r.at, at)?;
                stack.push(Frame {
                    kind: Kind::List,
                    left: n + 1,
                    terms: Vec::with_capacity(n + 1),
                });
                None
            }
            109 => {
                let n = r.u32()? as usize;
                Some(OwnedTerm::Binary(r.take(n)?.to_vec()))
            }
            77 => {
                let n = r.u32()? as usize;
                let bits = r.u8()?;
                if n == 0 || !(1..=8).contains(&bits) {
                    return Err(invalid(at, "invalid bitstring size"));
                }
                let mut b = r.take(n)?.to_vec();
                if bits == 8 {
                    Some(OwnedTerm::Binary(b))
                } else {
                    let mask = (1_u8 << (8 - bits)) - 1;
                    b[n - 1] &= !mask;
                    Some(OwnedTerm::BitString { bytes: b, bits })
                }
            }
            110 | 111 => {
                let n = if tag == 110 {
                    r.u8()? as usize
                } else {
                    r.u32()? as usize
                };
                let sign = r.u8()?;
                if sign > 1 {
                    return Err(invalid(at, "invalid bignum sign"));
                }
                let b = r.take(n)?;
                Some(OwnedTerm::integer(BigInt::from_bytes_le(sign != 0, b)))
            }
            116 => {
                let n = r.u32()? as usize;
                let count = n
                    .checked_mul(2)
                    .ok_or_else(|| invalid(at, "map too large"))?;
                if count == 0 {
                    Some(OwnedTerm::Map(Vec::new()))
                } else {
                    check_count(count, r.bytes.len() - r.at, at)?;
                    stack.push(Frame {
                        kind: Kind::Map,
                        left: count,
                        terms: Vec::new(),
                    });
                    None
                }
            }
            103 | 88 => {
                let node = r.atom(translations)?;
                let id = r.u32()?;
                let serial = r.u32()?;
                let creation = if tag == 103 {
                    let value = r.u8()? as u32;
                    if value > 3 {
                        return Err(invalid(at, "invalid tiny creation"));
                    }
                    value
                } else {
                    r.u32()?
                };
                Some(OwnedTerm::Pid {
                    node,
                    id,
                    serial,
                    creation,
                })
            }
            102 | 89 | 120 => {
                let node = r.atom(translations)?;
                let id = if tag == 120 {
                    r.u64()?
                } else {
                    r.u32()? as u64
                };
                let creation = if tag == 102 {
                    let value = r.u8()? as u32;
                    if value > 3 {
                        return Err(invalid(at, "invalid tiny creation"));
                    }
                    value
                } else {
                    r.u32()?
                };
                Some(OwnedTerm::Port { node, id, creation })
            }
            101 | 114 | 90 => {
                let n = if tag == 101 { 1 } else { r.u16()? as usize };
                if n == 0 || n > 5 {
                    return Err(invalid(at, "invalid reference length"));
                }
                let node = r.atom(translations)?;
                let creation = if tag == 90 {
                    r.u32()?
                } else {
                    let value = r.u8()? as u32;
                    if value > 3 {
                        return Err(invalid(at, "invalid tiny creation"));
                    }
                    value
                };
                let mut ids = Vec::with_capacity(n);
                for i in 0..n {
                    let id = r.u32()?;
                    if i == 0 && tag != 90 && id >= (1 << 18) {
                        return Err(invalid(at, "invalid legacy reference id"));
                    }
                    ids.push(id);
                }
                Some(OwnedTerm::Ref {
                    node,
                    creation,
                    ids,
                })
            }
            113 => {
                stack.push(Frame {
                    kind: Kind::Export,
                    left: 3,
                    terms: Vec::new(),
                });
                None
            }
            112 => {
                let _size = r.u32()?;
                let arity = r.u8()?;
                let uniq: [u8; 16] = r.take(16)?.try_into().unwrap();
                let index = r.u32()?;
                let free = r.u32()? as usize;
                check_count(free.saturating_add(4), r.bytes.len() - r.at, at)?;
                stack.push(Frame {
                    kind: Kind::Fun {
                        arity,
                        uniq,
                        index,
                        free,
                    },
                    left: free + 4,
                    terms: Vec::new(),
                });
                None
            }
            67 => {
                let n = r.u32()? as usize;
                let exported = match r.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(invalid(at, "invalid record flags")),
                };
                check_count(
                    n.saturating_mul(2).saturating_add(2),
                    r.bytes.len() - r.at,
                    at,
                )?;
                stack.push(Frame {
                    kind: Kind::Record {
                        exported,
                        fields: n,
                    },
                    left: n * 2 + 2,
                    terms: Vec::new(),
                });
                None
            }
            121 => {
                let start = r.at;
                r.take(4)?;
                stack.push(Frame {
                    kind: Kind::Local { start },
                    left: 1,
                    terms: Vec::new(),
                });
                None
            }
            82 => {
                // Port of erts/emulator/beam/external.c:3038-3050 (dec_atom), OTP-29.1.1.
                let index = r.u8()? as usize;
                let atom = translations
                    .and_then(|table| table.get(index))
                    .ok_or_else(|| invalid(at, "atom cache reference outside translation table"))?;
                Some(OwnedTerm::Atom(atom.to_owned()))
            }
            117 => return Err(invalid(at, "obsolete fun")),
            _ => return Err(DecodeError::UnknownTag { tag, offset: at }),
        };
        if let Some(mut t) = term {
            loop {
                match stack.last_mut() {
                    None => return Ok((t, r.at)),
                    Some(frame) => {
                        frame.terms.push(t);
                        frame.left -= 1;
                        if frame.left != 0 {
                            break;
                        }
                        t = stack.pop().unwrap().finish(bytes, r.at)?;
                    }
                }
            }
        }
    }
}
fn check_count(count: usize, remaining: usize, at: usize) -> Result<(), DecodeError> {
    if count > remaining {
        Err(invalid(at, "container exceeds input"))
    } else {
        Ok(())
    }
}
