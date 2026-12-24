//! The packet-parser callbacks that build the HTTP and TLS terms for `tcp_inet`.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (packet_parser callbacks in tcp_message,
//! http_load_*), OTP-29.1.1.

use super::async_ops::send_async_error;
use super::deliver::DataWho;
use super::driver::am;
use super::raw::DrvBinary;
use super::socket::errno_str;
use super::spec::{Spec, erl_drv_output_term, erl_drv_send_term};
use crate::drv::Port;
use arinsal_packet::{HttpAtom, PacketCallbacks, PacketHttpUri, PacketType, UriType};
use arinsal_term::Term;

/// The `tcp_descriptor` argument of `packet_callbacks_inetdrv`: where a parsed packet goes.
pub(super) struct TcpPacketCallbacks {
    pub(super) handle: Port,
    /// `desc->inet.active == INET_PASSIVE` (the dequeued async caller) or the owner.
    pub(super) who: DataWho,
    /// `desc->inet.htype >= TCP_PB_HTTP_BIN`: HTTP strings are binaries.
    pub(super) string_as_bin: bool,
}

impl TcpPacketCallbacks {
    // Port of erts/emulator/drivers/common/inet_drv.c:2798 (http_load_string), OTP-29.1.1.
    fn http_load_string<'s, const N: usize>(&self, spec: &mut Spec<'s, N>, s: &'s [u8]) {
        if self.string_as_bin {
            spec.buf2binary(s);
        } else {
            spec.string(s);
        }
    }

    // Port of erts/emulator/drivers/common/inet_drv.c:2857 (http_load_uri), OTP-29.1.1.
    fn http_load_uri<'s, const N: usize>(&self, spec: &mut Spec<'s, N>, uri: &PacketHttpUri<'s>) {
        use arinsal_term::atoms;
        match uri.ty {
            UriType::Star => {
                spec.atom(Term::atom(atoms::TIMES));
            }
            UriType::AbsPath => {
                spec.atom(Term::atom(atoms::ABS_PATH));
                self.http_load_string(spec, uri.s1);
                spec.tuple(2);
            }
            UriType::Http | UriType::Https => {
                let scheme = if uri.ty == UriType::Http {
                    atoms::HTTP
                } else {
                    atoms::HTTPS
                };
                spec.atom(Term::atom(atoms::ABSOLUTEURI))
                    .atom(Term::atom(scheme));
                self.http_load_string(spec, uri.s1);
                if uri.port == 0 {
                    spec.atom(Term::atom(atoms::UNDEFINED));
                } else {
                    spec.int(i64::from(uri.port));
                }
                self.http_load_string(spec, uri.s2);
                spec.tuple(5);
            }
            UriType::String => self.http_load_string(spec, uri.s1),
            UriType::Scheme => {
                spec.atom(Term::atom(atoms::SCHEME));
                self.http_load_string(spec, uri.s1);
                self.http_load_string(spec, uri.s2);
                spec.tuple(3);
            }
        }
    }

    /// The head of the message: `{inet_async, S, Ref, {ok, ...` when passive, else
    /// `{Tag, S, ...` (`Tag` is `http`; `ssl_tls` carries its own tag and port).
    fn load_head<const N: usize>(&self, spec: &mut Spec<'_, N>, tag: Option<Term>) {
        match self.who {
            DataWho::Async(_, aref) => {
                spec.atom(am().inet_async)
                    .port(self.handle.id())
                    .int(i64::from(aref))
                    .atom(Term::atom(arinsal_term::atoms::OK));
            }
            DataWho::Active => {
                if let Some(tag) = tag {
                    spec.atom(tag).port(self.handle.id());
                }
            }
        }
    }

    /// Close and send: `erl_drv_send_term` to the dequeued caller, else `erl_drv_output_term`
    /// (`active_size` closes the active tuple; 0 sends the value itself).
    fn send<const N: usize>(&self, spec: &mut Spec<'_, N>, active_size: usize) -> i32 {
        match self.who {
            DataWho::Async(caller, _) => {
                spec.tuple(2).tuple(4);
                erl_drv_send_term(self.handle, caller, spec)
            }
            DataWho::Active => {
                if active_size > 0 {
                    spec.tuple(active_size);
                }
                erl_drv_output_term(self.handle, spec)
            }
        }
    }
}

/// `packet_callbacks` of inet_drv.
// Port of erts/emulator/drivers/common/inet_drv.c:2811-3155 (http_response_inetdrv,
// http_request_inetdrv, http_eoh_inetdrv, http_header_inetdrv, http_error_inetdrv,
// ssl_tls_inetdrv, packet_callbacks), OTP-29.1.1.
impl PacketCallbacks for TcpPacketCallbacks {
    fn http_response(&mut self, major: i32, minor: i32, status: i32, phrase: &[u8]) -> i32 {
        let mut spec = Spec::<27>::new();
        self.load_head(&mut spec, Some(Term::atom(arinsal_term::atoms::HTTP)));
        spec.atom(Term::atom(arinsal_term::atoms::HTTP_RESPONSE))
            .int(i64::from(major))
            .int(i64::from(minor))
            .tuple(2)
            .int(i64::from(status));
        self.http_load_string(&mut spec, phrase);
        spec.tuple(4);
        self.send(&mut spec, 3)
    }
    fn http_request(
        &mut self,
        meth: Option<&HttpAtom>,
        meth_str: &[u8],
        uri: &PacketHttpUri<'_>,
        major: i32,
        minor: i32,
    ) -> i32 {
        let mut spec = Spec::<43>::new();
        self.load_head(&mut spec, Some(Term::atom(arinsal_term::atoms::HTTP)));
        spec.atom(Term::atom(arinsal_term::atoms::HTTP_REQUEST));
        match meth {
            Some(atom) => {
                spec.atom(atom.atom());
            }
            None => self.http_load_string(&mut spec, meth_str),
        }
        self.http_load_uri(&mut spec, uri);
        spec.int(i64::from(major))
            .int(i64::from(minor))
            .tuple(2)
            .tuple(4);
        self.send(&mut spec, 3)
    }
    fn http_eoh(&mut self) -> i32 {
        let mut spec = Spec::<14>::new();
        self.load_head(&mut spec, Some(Term::atom(arinsal_term::atoms::HTTP)));
        spec.atom(Term::atom(arinsal_term::atoms::HTTP_EOH));
        self.send(&mut spec, 3)
    }
    fn http_header(
        &mut self,
        name: Option<&HttpAtom>,
        name_str: &[u8],
        oname: &[u8],
        value: &[u8],
    ) -> i32 {
        let mut spec = Spec::<27>::new();
        self.load_head(&mut spec, Some(Term::atom(arinsal_term::atoms::HTTP)));
        spec.atom(Term::atom(arinsal_term::atoms::HTTP_HEADER));
        match name {
            Some(atom) => {
                spec.int(atom.index as i64 + 1).atom(atom.atom());
            }
            None => {
                spec.int(0);
                self.http_load_string(&mut spec, name_str);
            }
        }
        self.http_load_string(&mut spec, oname);
        self.http_load_string(&mut spec, value);
        spec.tuple(5);
        self.send(&mut spec, 3)
    }
    fn http_error(&mut self, buf: &[u8]) -> i32 {
        let mut spec = Spec::<19>::new();
        self.load_head(&mut spec, Some(Term::atom(arinsal_term::atoms::HTTP)));
        spec.atom(Term::atom(arinsal_term::atoms::HTTP_ERROR));
        self.http_load_string(&mut spec, buf);
        spec.tuple(2);
        self.send(&mut spec, 3)
    }
    fn ssl_tls(&mut self, ty: u32, major: u32, minor: u32, data: &[u8], prefix: &[u8]) -> i32 {
        // driver_alloc_binary(plen + len) holding the prefix and the record.
        let len = prefix.len() + data.len();
        let Some(mut bin) = DrvBinary::alloc(len) else {
            // async_error(&desc->inet, ENOMEM)
            if let DataWho::Async(caller, aref) = self.who {
                return send_async_error(self.handle, aref, caller, &errno_str(libc::ENOMEM));
            }
            return -1;
        };
        {
            let bytes = bin
                .bytes_mut_unique()
                .expect("a new driver binary is unique");
            bytes[..prefix.len()].write_copy_of_slice(prefix);
            bytes[prefix.len()..len].write_copy_of_slice(data);
        }
        let mut spec = Spec::<30>::new();
        self.load_head(&mut spec, None);
        // {ssl_tls,S,ContentType,{Major,Minor},Bin}
        spec.atom(Term::atom(arinsal_term::atoms::SSL_TLS))
            .port(self.handle.id())
            .int(i64::from(ty))
            .int(i64::from(major))
            .int(i64::from(minor))
            .tuple(2)
            .binary(&bin, 0, len)
            .tuple(5);
        // driver_free_binary(bin) when `bin` drops.
        self.send(&mut spec, 0)
    }
}

pub(super) fn packet_type(htype: i32) -> Option<PacketType> {
    // Port of erts/emulator/beam/packet_parser.h TCP_PB_*, OTP-29.1.1.
    Some(match htype {
        0 => PacketType::Raw,
        1 => PacketType::Length1,
        2 => PacketType::Length2,
        3 => PacketType::Length4,
        4 => PacketType::Asn1,
        5 => PacketType::Sunrm,
        6 => PacketType::Cdr,
        7 => PacketType::Fcgi,
        8 => PacketType::Line,
        9 => PacketType::Tpkt,
        10 => PacketType::Http,
        11 => PacketType::Httph,
        12 => PacketType::SslTls,
        13 => PacketType::HttpBin,
        14 => PacketType::HttphBin,
        _ => return None,
    })
}
