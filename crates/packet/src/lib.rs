//! OTP 29.1.1 packet framing and `erlang:decode_packet/3`.

#![forbid(unsafe_code)]

mod parser;

pub use parser::{
    HTTP_HEADERS, HttpAtom, PacketCallbacks, PacketHttpUri, PacketOptions, PacketState, PacketType,
    UriType, packet_get_body, packet_get_length, packet_parse,
};

use std::sync::Arc;

use arinsal_term::erl_bits::with_binary_bytes;
use arinsal_term::erl_term::{for_each_list_term, tuple_pair};
use arinsal_term::{HeapAlloc, Node, Term, TermBuilder, atoms, global_atoms};

/// Failure of `decode_packet_3` before a result tuple.
pub enum DecodePacketError {
    /// `BIF_ERROR(BIF_P, BADARG)`.
    Badarg,
    /// `BIF_P->fvalue = am_badopt; BIF_ERROR(BADARG | EXF_HAS_EXT_INFO)`.
    Badopt,
}

struct Heap<'a, H: HeapAlloc + ?Sized>(&'a mut H);
impl<H: HeapAlloc + ?Sized> HeapAlloc for Heap<'_, H> {
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        self.0.hrelease(endp, ptr)
    }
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
fn options(value: Term, ty: PacketType) -> Option<PacketOptions> {
    let mut result = PacketOptions::default();
    for_each_list_term(value, |item| {
        let (name, value) = tuple_pair(item).ok_or(())?;
        let name = name.as_atom().ok_or(())?;
        let n = integer(value).ok_or(())?;
        match name {
            atoms::PACKET_SIZE => result.packet_size = n,
            atoms::LINE_LENGTH => result.line_length = n,
            atoms::LINE_DELIMITER if ty == PacketType::Line && n <= 255 => {
                result.line_delimiter = n as u8
            }
            _ => return Err(()),
        }
        Ok(())
    })
    .ok()?;
    Some(result)
}

/// `struct packet_callback_args`.
// Port of erts/emulator/beam/erl_bif_port.c:1262 (packet_callback_args), OTP-29.1.1.
struct PacketCallbackArgs<'a, A: HeapAlloc + ?Sized> {
    heap: &'a mut A,
    res: Option<Term>,
    /// Return strings as binaries (`http_bin`).
    string_as_bin: bool,
    aligned: &'a [u8],
    orig: Term,
}

impl<A: HeapAlloc + ?Sized> PacketCallbackArgs<'_, A> {
    fn builder(&mut self) -> TermBuilder<'_, A> {
        TermBuilder::new(&mut *self.heap)
    }

    /// A string of the packet as a sub binary of the argument, a parser-local one as a new
    /// binary, or a list.
    // Port of erts/emulator/beam/erl_bif_port.c:1276 (http_bld_string), OTP-29.1.1.
    fn http_bld_string(&mut self, s: &[u8]) -> Term {
        if self.string_as_bin {
            let base = self.aligned.as_ptr() as usize;
            let offset = (s.as_ptr() as usize).wrapping_sub(base);
            if offset >= self.aligned.len() {
                return self.builder().new_binary_from_data(s);
            }
            let orig = self.orig;
            self.builder()
                .sub_binary_bif(orig, offset * 8, s.len() * 8)
                .expect("HAlloc")
        } else {
            self.builder().byte_string_list(s)
        }
    }

    // Port of erts/emulator/beam/erl_bif_port.c:1315 (http_bld_uri), OTP-29.1.1.
    fn http_bld_uri(&mut self, uri: &PacketHttpUri<'_>) -> Term {
        if uri.ty == UriType::Star {
            return Term::atom(atoms::TIMES);
        }
        let s1 = self.http_bld_string(uri.s1);
        match uri.ty {
            UriType::AbsPath => self.builder().tuple2(Term::atom(atoms::ABS_PATH), s1),
            UriType::Http | UriType::Https => {
                let s2 = self.http_bld_string(uri.s2);
                let scheme = if uri.ty == UriType::Http {
                    atoms::HTTP
                } else {
                    atoms::HTTPS
                };
                let port = if uri.port == 0 {
                    Term::atom(atoms::UNDEFINED)
                } else {
                    small(uri.port)
                };
                self.builder().tuple5(
                    Term::atom(atoms::ABSOLUTEURI),
                    Term::atom(scheme),
                    s1,
                    port,
                    s2,
                )
            }
            UriType::String => s1,
            UriType::Scheme => {
                let s2 = self.http_bld_string(uri.s2);
                self.builder().tuple3(Term::atom(atoms::SCHEME), s1, s2)
            }
            UriType::Star => unreachable!(),
        }
    }
}

fn small(n: i32) -> Term {
    Term::small(i64::from(n)).expect("an int is a small")
}

impl HttpAtom {
    /// `http_atom_t.atom`: the atom of a known method or header name.
    pub fn atom(&self) -> Term {
        Term::atom(global_atoms().intern(self.name).expect("HTTP atom"))
    }
}

/// `packet_callbacks_erl`.
// Port of erts/emulator/beam/erl_bif_port.c:1294-1468 (http_*_erl, ssl_tls_erl,
// packet_callbacks_erl), OTP-29.1.1.
impl<A: HeapAlloc + ?Sized> PacketCallbacks for PacketCallbackArgs<'_, A> {
    fn http_response(&mut self, major: i32, minor: i32, status: i32, phrase: &[u8]) -> i32 {
        // {http_response,{Major,Minor},Status,"Phrase"}
        let phrase = self.http_bld_string(phrase);
        let ver = self.builder().tuple2(small(major), small(minor));
        self.res = Some(self.builder().tuple4(
            Term::atom(atoms::HTTP_RESPONSE),
            ver,
            small(status),
            phrase,
        ));
        1
    }
    fn http_request(
        &mut self,
        meth: Option<&HttpAtom>,
        meth_str: &[u8],
        uri: &PacketHttpUri<'_>,
        major: i32,
        minor: i32,
    ) -> i32 {
        // {http_request,Meth,Uri,Version}
        let meth = match meth {
            Some(atom) => atom.atom(),
            None => self.http_bld_string(meth_str),
        };
        let uri = self.http_bld_uri(uri);
        let ver = self.builder().tuple2(small(major), small(minor));
        self.res = Some(
            self.builder()
                .tuple4(Term::atom(atoms::HTTP_REQUEST), meth, uri, ver),
        );
        1
    }
    fn http_eoh(&mut self) -> i32 {
        self.res = Some(Term::atom(atoms::HTTP_EOH));
        1
    }
    fn http_header(
        &mut self,
        name: Option<&HttpAtom>,
        name_str: &[u8],
        oname: &[u8],
        value: &[u8],
    ) -> i32 {
        // {http_header,Bit,Name,Oname,Value}
        let (bit, name) = match name {
            Some(atom) => (small(atom.index as i32 + 1), atom.atom()),
            None => (small(0), self.http_bld_string(name_str)),
        };
        let oname = self.http_bld_string(oname);
        let value = self.http_bld_string(value);
        self.res =
            Some(
                self.builder()
                    .tuple5(Term::atom(atoms::HTTP_HEADER), bit, name, oname, value),
            );
        1
    }
    fn http_error(&mut self, buf: &[u8]) -> i32 {
        // {http_error,Line}
        let line = self.http_bld_string(buf);
        self.res = Some(self.builder().tuple2(Term::atom(atoms::HTTP_ERROR), line));
        1
    }
    fn ssl_tls(&mut self, ty: u32, major: u32, minor: u32, data: &[u8], prefix: &[u8]) -> i32 {
        let bin = self
            .builder()
            .binary_from_fn(prefix.len() + data.len(), |bytes| {
                bytes[..prefix.len()].copy_from_slice(prefix);
                bytes[prefix.len()..].copy_from_slice(data);
            })
            .expect("HAlloc");
        // {ssl_tls,NIL,ContentType,{Major,Minor},Bin}
        let ver = self
            .builder()
            .tuple2(small(major as i32), small(minor as i32));
        self.res = Some(self.builder().tuple5(
            Term::atom(atoms::SSL_TLS),
            Term::NIL,
            small(ty as i32),
            ver,
            bin,
        ));
        1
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
    let opts = options(opts, ty).ok_or(DecodePacketError::Badarg)?;
    let mut heap = Heap(heap);
    with_binary_bytes(data, |view| {
        if view.bit_len() % 8 != 0 {
            return None;
        }
        // erts_get_aligned_binary_bytes: an unaligned argument is copied.
        let (first, length) = (view.start_bit() / 8, view.bit_len() / 8);
        let aligned_copy;
        let aligned = if view.start_bit() % 8 == 0 {
            &view.bytes()[first..first + length]
        } else {
            let mut bytes = vec![0_u8; length];
            copy_bitstring_bytes(&mut bytes, view.bytes(), view.start_bit());
            aligned_copy = bytes;
            &aligned_copy[..]
        };
        Some(decode_aligned(&mut heap, ty, opts, data, aligned))
    })
    .ok_or(DecodePacketError::Badarg)?
    .ok_or(DecodePacketError::Badarg)
}

/// The part of `decode_packet_3` after `erts_get_aligned_binary_bytes`.
// Port of erts/emulator/beam/erl_bif_port.c:1555-1615 (decode_packet_3), OTP-29.1.1.
fn decode_aligned<H: HeapAlloc + ?Sized>(
    heap: &mut Heap<'_, H>,
    ty: PacketType,
    opts: PacketOptions,
    orig: Term,
    aligned: &[u8],
) -> Term {
    let mut http_state = PacketState::default();
    let packet_sz = packet_get_length(ty, aligned, opts, &mut http_state);
    if packet_sz < 0 {
        return TermBuilder::new(heap).tuple2(Term::atom(atoms::ERROR), Term::atom(atoms::INVALID));
    }
    let packet_sz = packet_sz as usize;
    if packet_sz == 0 || packet_sz > aligned.len() {
        let required = if packet_sz == 0 {
            Term::atom(atoms::UNDEFINED)
        } else {
            // erts_make_integer(packet_sz, BIF_P)
            TermBuilder::new(&mut *heap).int_from_u64(packet_sz as u64)
        };
        return TermBuilder::new(heap).tuple2(Term::atom(atoms::MORE), required);
    }
    // We got a whole packet, parse it.
    let frame = &aligned[..packet_sz];
    let body = packet_get_body(ty, frame);
    let mut pca = PacketCallbackArgs {
        heap,
        res: None,
        string_as_bin: matches!(ty, PacketType::HttpBin | PacketType::HttphBin),
        aligned,
        orig,
    };
    let code = packet_parse(ty, frame, &mut http_state, &mut pca);
    if code < 0 {
        return TermBuilder::new(pca.heap)
            .tuple2(Term::atom(atoms::ERROR), Term::atom(atoms::INVALID));
    }
    let res = match pca.res {
        Some(res) => res,
        None => {
            // No special packet parsing, make plain binary.
            let start = body.as_ptr() as usize - aligned.as_ptr() as usize;
            TermBuilder::new(&mut *pca.heap)
                .sub_binary_bif(orig, start * 8, body.len() * 8)
                .expect("HAlloc")
        }
    };
    let rest = TermBuilder::new(&mut *pca.heap)
        .sub_binary_bif(orig, packet_sz * 8, (aligned.len() - packet_sz) * 8)
        .expect("HAlloc");
    TermBuilder::new(pca.heap).tuple3(Term::atom(atoms::OK), res, rest)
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
