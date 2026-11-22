//! OTP 29.1.1 packet framing and `erlang:decode_packet/3`.

#![forbid(unsafe_code)]

mod parser;

pub use parser::{
    HTTP_HEADERS, HttpPacket, HttpUri, Packet, PacketOptions, PacketResult, PacketState,
    PacketType, parse, parse_with_state,
};

use std::sync::Arc;

use arinsal_bifs::BifError;
use arinsal_etf::OwnedTerm as O;
use arinsal_term::erl_bits::with_binary_bytes;
use arinsal_term::erl_term::{ListWalkError, for_each_list_term, tuple_pair};
use arinsal_term::{HeapAlloc, Node, Term, TermBuilder, atoms, from_owned};

/// Failure of `decode_packet_3` before a result tuple.
pub enum DecodePacketError {
    /// `BIF_ERROR(BIF_P, BADARG)`.
    Badarg,
    /// `BIF_P->fvalue = am_badopt; BIF_ERROR(BADARG | EXF_HAS_EXT_INFO)`.
    Badopt,
}

struct Heap<'a, H: HeapAlloc + ?Sized>(&'a mut H);
impl<H: HeapAlloc + ?Sized> HeapAlloc for Heap<'_, H> {
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        self.0.alloc(words)
    }
    // The sub binaries are `HAlloc`ed while the factory holds `HEAP_TOP == HEAP_LIMIT`, so they
    // always land in heap fragments.
    // Port of erts/emulator/beam/erl_bif_port.c (decode_packet_3, erts_factory_proc_init), OTP-29.1.1.
    fn alloc_fragment_only(&mut self, words: usize) -> Option<*mut u64> {
        self.0.alloc_fragment_only(words)
    }
    fn retain_binary(&mut self, value: Arc<arinsal_term::RefcBinary>) {
        self.0.retain_binary(value)
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_term::OwnedBinaryRef>,
    ) {
        HeapAlloc::link_bin_ref(self.0, bin_ref, writable, overhead_words, owner)
    }
    fn retain_writable_binary(&mut self, value: Arc<arinsal_term::WritableBinary>) {
        self.0.retain_writable_binary(value)
    }
    fn supports_writable_binary(&self) -> bool {
        self.0.supports_writable_binary()
    }
    fn add_bin_vheap(&mut self, words: u64) {
        self.0.add_bin_vheap(words)
    }
    fn retain_writable_binary_with_apparent_size(
        &mut self,
        binary: Arc<arinsal_term::WritableBinary>,
        apparent_size_bits: usize,
    ) {
        self.0
            .retain_writable_binary_with_apparent_size(binary, apparent_size_bits)
    }
    fn update_writable_binary_overhead(
        &mut self,
        source: Term,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        self.0
            .update_writable_binary_overhead(source, old_size_bits, new_size_bits)
    }
    fn link_external_binary(
        &mut self,
        bin_ref: *mut u64,
        binary: Arc<arinsal_term::ExternalBinary>,
    ) {
        self.0.link_external_binary(bin_ref, binary)
    }
    fn supports_external_binary(&self) -> bool {
        self.0.supports_external_binary()
    }
    fn link_node(&mut self, thing: *mut u64, value: Node) {
        self.0.link_node(thing, value)
    }
    fn link_magic_ref(&mut self, thing: *mut u64, owner: arinsal_term::MagicBin) {
        self.0.link_magic_ref(thing, owner)
    }
    fn supports_magic(&self) -> bool {
        self.0.supports_magic()
    }
}

fn atom(s: &str) -> O {
    O::atom(s)
}
fn tuple(xs: Vec<O>) -> O {
    O::Tuple(xs)
}
fn byte_string(bytes: &[u8], binary: bool) -> O {
    if binary {
        O::Binary(bytes.to_vec())
    } else {
        O::list(bytes.iter().map(|b| O::Int(*b as i64)).collect())
    }
}
fn integer(value: Term) -> Option<u32> {
    u32::try_from(value.as_small()?).ok()
}
fn type_of(value: Term) -> Option<PacketType> {
    if let Some(number) = value.as_small() {
        return match number {
            0 => Some(PacketType::Raw),
            1 => Some(PacketType::Length1),
            2 => Some(PacketType::Length2),
            4 => Some(PacketType::Length4),
            _ => None,
        };
    }
    Some(match value.as_atom()? {
        atoms::RAW => PacketType::Raw,
        atoms::ASN1 => PacketType::Asn1,
        atoms::SUNRM => PacketType::Sunrm,
        atoms::CDR => PacketType::Cdr,
        atoms::FCGI => PacketType::Fcgi,
        atoms::LINE => PacketType::Line,
        atoms::TPKT => PacketType::Tpkt,
        atoms::HTTP => PacketType::Http,
        atoms::HTTPH => PacketType::Httph,
        atoms::HTTP_BIN => PacketType::HttpBin,
        atoms::HTTPH_BIN => PacketType::HttphBin,
        atoms::SSL_TLS => PacketType::SslTls,
        _ => return None,
    })
}
fn options(value: Term, ty: PacketType) -> Result<PacketOptions, BifError> {
    let mut result = PacketOptions::default();
    for_each_list_term(value, |item| {
        let (name, value) = tuple_pair(item).ok_or(BifError::BADARG)?;
        let name = name.as_atom().ok_or(BifError::BADARG)?;
        let n = integer(value).ok_or(BifError::BADARG)?;
        match name {
            atoms::PACKET_SIZE => result.packet_size = n,
            atoms::LINE_LENGTH => result.line_length = n,
            atoms::LINE_DELIMITER if ty == PacketType::Line && n <= 255 => {
                result.line_delimiter = n as u8
            }
            _ => return Err(BifError::BADARG),
        }
        Ok(())
    })
    .map_err(|error| match error {
        ListWalkError::Improper => BifError::BADARG,
        ListWalkError::Visit(error) => error,
    })?;
    Ok(result)
}

/// What `decode_packet` found in the binary, with the binary positions of the parts that
/// erts returns as sub-binaries of its argument.
enum Decoded {
    Invalid,
    More(Option<usize>),
    Packet {
        body: Body,
        rest_start: usize,
        rest_len: usize,
    },
}

enum Body {
    Sub { start: usize, len: usize },
    Term(O),
}

fn offset_of(data: &[u8], part: &[u8]) -> usize {
    (part.as_ptr() as usize).saturating_sub(data.as_ptr() as usize)
}

fn decode(data: &[u8], ty: PacketType, opts: PacketOptions) -> Decoded {
    match parse(ty, data, opts) {
        PacketResult::Error => Decoded::Invalid,
        PacketResult::More(length) => Decoded::More(length),
        PacketResult::Ok { packet, rest } => {
            let body = match packet {
                Packet::Bytes(bytes) => Body::Sub {
                    start: offset_of(data, bytes),
                    len: bytes.len(),
                },
                Packet::Http(http) => Body::Term(http_term(
                    http,
                    matches!(ty, PacketType::HttpBin | PacketType::HttphBin),
                )),
                Packet::SslTls {
                    content_type,
                    major,
                    minor,
                    data,
                } => Body::Term(tuple(vec![
                    atom("ssl_tls"),
                    O::Nil,
                    O::Int(content_type as i64),
                    tuple(vec![O::Int(major as i64), O::Int(minor as i64)]),
                    O::Binary(data),
                ])),
            };
            Decoded::Packet {
                body,
                rest_start: offset_of(data, rest),
                rest_len: rest.len(),
            }
        }
    }
}

/// `decode_packet_3` on a process heap (`HAlloc` never fails).
// Port of erts/emulator/beam/erl_bif_port.c:1476 (decode_packet_3), OTP-29.1.1.
pub fn decode_packet_on<H: HeapAlloc + ?Sized>(
    heap: &mut H,
    ty: Term,
    data: Term,
    opts: Term,
) -> Result<Term, DecodePacketError> {
    let Some(ty) = type_of(ty) else {
        return Err(DecodePacketError::Badopt);
    };
    let opts = options(opts, ty).map_err(|_| DecodePacketError::Badarg)?;
    let decoded = with_binary_bytes(data, |view| {
        if view.bit_len() % 8 != 0 {
            return None;
        }
        let (first, length) = (view.start_bit() / 8, view.bit_len() / 8);
        if view.start_bit() % 8 == 0 {
            return Some(decode(&view.bytes()[first..first + length], ty, opts));
        }
        let mut aligned = vec![0_u8; length];
        copy_bitstring_bytes(&mut aligned, view.bytes(), view.start_bit());
        Some(decode(&aligned, ty, opts))
    })
    .ok_or(DecodePacketError::Badarg)?
    .ok_or(DecodePacketError::Badarg)?;
    let mut heap = Heap(heap);
    Ok(match decoded {
        Decoded::Invalid => TermBuilder::new(&mut heap)
            .tuple(&[Term::atom(atoms::ERROR), Term::atom(atoms::INVALID)])
            .expect("HAlloc"),
        Decoded::More(length) => match length {
            None => TermBuilder::new(&mut heap)
                .tuple(&[Term::atom(atoms::MORE), Term::atom(atoms::UNDEFINED)])
                .expect("HAlloc"),
            Some(n) => match Term::small(n as i64) {
                Some(small) => TermBuilder::new(&mut heap)
                    .tuple(&[Term::atom(atoms::MORE), small])
                    .expect("HAlloc"),
                None => from_owned(&tuple(vec![atom("more"), O::Int(n as i64)]), &mut heap)
                    .expect("HAlloc"),
            },
        },
        Decoded::Packet {
            body,
            rest_start,
            rest_len,
        } => {
            let ok = Term::atom(atoms::OK);
            let body = match body {
                Body::Sub { start, len } => TermBuilder::new(&mut heap)
                    .sub_binary_bif(data, start * 8, len * 8)
                    .expect("HAlloc"),
                Body::Term(term) => from_owned(&term, &mut heap).expect("HAlloc"),
            };
            let rest = TermBuilder::new(&mut heap)
                .sub_binary_bif(data, rest_start * 8, rest_len * 8)
                .expect("HAlloc");
            TermBuilder::new(&mut heap)
                .tuple(&[ok, body, rest])
                .expect("HAlloc")
        }
    })
}

/// Copy `out.len()` whole bytes starting at bit `start_bit` of `source`.
fn copy_bitstring_bytes(out: &mut [u8], source: &[u8], start_bit: usize) {
    let (first, shift) = (start_bit / 8, start_bit % 8);
    for (index, byte) in out.iter_mut().enumerate() {
        let high = source[first + index] << shift;
        let low = source
            .get(first + index + 1)
            .map_or(0, |next| next >> (8 - shift));
        *byte = high | low;
    }
}

fn http_term(http: HttpPacket, binary: bool) -> O {
    match http {
        HttpPacket::Eoh => atom("http_eoh"),
        HttpPacket::Error(line) => tuple(vec![atom("http_error"), byte_string(&line, binary)]),
        HttpPacket::Response {
            major,
            minor,
            status,
            phrase,
        } => tuple(vec![
            atom("http_response"),
            tuple(vec![O::Int(major as i64), O::Int(minor as i64)]),
            O::Int(status as i64),
            byte_string(&phrase, binary),
        ]),
        HttpPacket::Request {
            method,
            known_method,
            uri,
            major,
            minor,
        } => {
            let method = if known_method {
                atom(std::str::from_utf8(&method).unwrap())
            } else {
                byte_string(&method, binary)
            };
            tuple(vec![
                atom("http_request"),
                method,
                uri_term(uri, binary),
                tuple(vec![O::Int(major as i64), O::Int(minor as i64)]),
            ])
        }
        HttpPacket::Header {
            index,
            known_name,
            name,
            original_name,
            value,
        } => {
            let name = if let Some(known) = known_name {
                atom(known)
            } else {
                byte_string(&name, binary)
            };
            tuple(vec![
                atom("http_header"),
                O::Int(index as i64),
                name,
                byte_string(&original_name, binary),
                byte_string(&value, binary),
            ])
        }
    }
}
fn uri_term(uri: HttpUri, binary: bool) -> O {
    match uri {
        HttpUri::Star => atom("*"),
        HttpUri::String(s) => byte_string(&s, binary),
        HttpUri::AbsPath(s) => tuple(vec![atom("abs_path"), byte_string(&s, binary)]),
        HttpUri::Scheme { scheme, rest } => tuple(vec![
            atom("scheme"),
            byte_string(&scheme, binary),
            byte_string(&rest, binary),
        ]),
        HttpUri::Absolute {
            scheme,
            host,
            port,
            path,
        } => tuple(vec![
            atom("absoluteURI"),
            atom(scheme),
            byte_string(&host, binary),
            port.map_or_else(|| atom("undefined"), |p| O::Int(p as i64)),
            byte_string(&path, binary),
        ]),
    }
}

#[cfg(test)]
use arinsal_term_test_symbols as _;
