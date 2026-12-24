//! `ErlDrvTermData` specs: the `Spec` builder and the `erl_drv_output_term` /
//! `erl_drv_send_term` calls that send them.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (LOAD_* macros, erl_drv_output_term use),
//! OTP-29.1.1.

use super::raw::DrvBinary;
use crate::Pid;
use crate::drv::{Port, layout};
use arinsal_term::Term;

/// `ErlDrvTermData spec[N]` and its fill index `i`, filled by the `LOAD_*` macros of
/// inet_drv.c; every sender declares the size erts gives its array. The `STRING`,
/// `BUF2BINARY`, `BINARY` and `EXT2TERM` entries point at data borrowed for `'a`.
// Port of erts/emulator/drivers/common/inet_drv.c:1721-1801 (LOAD_* macros), OTP-29.1.1.
pub(crate) struct Spec<'a, const N: usize> {
    pub(super) v: [std::mem::MaybeUninit<usize>; N],
    pub(super) i: usize,
    data: std::marker::PhantomData<&'a [u8]>,
}

/// `PACKET_ERL_DRV_TERM_DATA_LEN` without `HAVE_SCTP` (no `sctp_inet` driver here): the spec
/// of a packet that may carry an address and ancillary data.
pub(crate) const PACKET_ERL_DRV_TERM_DATA_LEN: usize = 64;

/// `LOAD_ATOM_CNT`.
pub(crate) const LOAD_ATOM_CNT: usize = 2;
/// `LOAD_INT_CNT`.
pub(super) const LOAD_INT_CNT: usize = 2;
/// `LOAD_UINT_CNT`.
pub(super) const LOAD_UINT_CNT: usize = 2;
/// `LOAD_PORT_CNT`.
pub(crate) const LOAD_PORT_CNT: usize = 2;
/// `LOAD_TUPLE_CNT`.
pub(crate) const LOAD_TUPLE_CNT: usize = 2;
/// `LOAD_EXT_CNT`.
pub(super) const LOAD_EXT_CNT: usize = 3;

impl<'a, const N: usize> Spec<'a, N> {
    #[inline(always)]
    pub(crate) fn new() -> Self {
        Self {
            v: [const { std::mem::MaybeUninit::uninit() }; N],
            i: 0,
            data: std::marker::PhantomData,
        }
    }

    /// `(vec)[i] = tag, (vec)[i+1..] = args, i + LOAD_*_CNT`.
    #[inline(always)]
    fn load<const K: usize>(&mut self, words: [usize; K]) -> &mut Self {
        self.v[self.i..self.i + K].write_copy_of_slice(&words);
        self.i += K;
        self
    }

    /// `LOAD_ATOM`.
    pub(crate) fn atom(&mut self, atom: Term) -> &mut Self {
        self.load([layout::ERL_DRV_ATOM as usize, atom.tagged_word() as usize])
    }

    /// `LOAD_INT`.
    pub(crate) fn int(&mut self, value: i64) -> &mut Self {
        self.load([layout::ERL_DRV_INT as usize, value as isize as usize])
    }

    /// `LOAD_UINT`.
    pub(super) fn uint(&mut self, value: u64) -> &mut Self {
        self.load([layout::ERL_DRV_UINT as usize, value as usize])
    }

    /// `LOAD_PORT`.
    pub(crate) fn port(&mut self, port: Term) -> &mut Self {
        self.load([layout::ERL_DRV_PORT as usize, port.tagged_word() as usize])
    }

    /// `LOAD_BINARY(spec, i, bin, offs, len)`: `bin` is the driver binary's `ErlDrvBinary`.
    pub(super) fn binary(&mut self, bin: &'a DrvBinary, offs: usize, len: usize) -> &mut Self {
        let bin = bin.as_ptr() as usize;
        self.load([layout::ERL_DRV_BINARY as usize, bin, len, offs])
    }

    /// `LOAD_BUF2BINARY`.
    pub(crate) fn buf2binary(&mut self, buf: &'a [u8]) -> &mut Self {
        self.load([
            layout::ERL_DRV_BUF2BINARY as usize,
            buf.as_ptr() as usize,
            buf.len(),
        ])
    }

    /// `LOAD_STRING`.
    pub(super) fn string(&mut self, s: &'a [u8]) -> &mut Self {
        self.load([
            layout::ERL_DRV_STRING as usize,
            s.as_ptr() as usize,
            s.len(),
        ])
    }

    /// `LOAD_STRING_CONS`.
    pub(super) fn string_cons(&mut self, s: &'a [u8]) -> &mut Self {
        self.load([
            layout::ERL_DRV_STRING_CONS as usize,
            s.as_ptr() as usize,
            s.len(),
        ])
    }

    /// `LOAD_TUPLE`.
    pub(crate) fn tuple(&mut self, size: usize) -> &mut Self {
        self.load([layout::ERL_DRV_TUPLE as usize, size])
    }

    /// `LOAD_NIL`.
    pub(crate) fn nil(&mut self) -> &mut Self {
        self.load([layout::ERL_DRV_NIL as usize])
    }

    /// `LOAD_LIST`.
    pub(crate) fn list(&mut self, size: usize) -> &mut Self {
        self.load([layout::ERL_DRV_LIST as usize, size])
    }

    /// `LOAD_EXT`.
    pub(super) fn ext(&mut self, buf: &'a [u8]) -> &mut Self {
        self.load([
            layout::ERL_DRV_EXT2TERM as usize,
            buf.as_ptr() as usize,
            buf.len(),
        ])
    }
}

/// `erl_drv_output_term(desc->dport, spec, i)`: the term to the port owner.
// Port of erts/emulator/beam/io.c:6248 (erl_drv_output_term), OTP-29.1.1.
pub(crate) fn erl_drv_output_term<const N: usize>(port: Port, spec: &Spec<'_, N>) -> i32 {
    match crate::port::io::deliver_term_check_port(port.id(), true) {
        Ok((prt, connected)) => {
            crate::port::io::driver_deliver_inet_term(prt, connected, spec.as_slice())
        }
        Err(res) => res,
    }
}

/// `erl_drv_send_term(desc->dport, to, spec, i)`.
// Port of erts/emulator/beam/io.c:6283 (erl_drv_send_term), OTP-29.1.1.
pub(crate) fn erl_drv_send_term<const N: usize>(port: Port, to: Pid, spec: &Spec<'_, N>) -> i32 {
    match crate::port::io::deliver_term_check_port(port.id(), false) {
        Ok((prt, _)) => crate::port::io::driver_deliver_inet_term(prt, Some(to), spec.as_slice()),
        Err(res) => res,
    }
}
