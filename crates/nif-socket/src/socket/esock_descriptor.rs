//! Port of `ESockDescriptor` in erts/emulator/nifs/common/prim_socket_int.h, OTP-29.1.1.
//!
//! The socket NIF resource *is* this descriptor: `esock_alloc_descriptor` allocates it as
//! the `enif_alloc_resource` user data. Mutexes are the erts split (`readMtx`, `writeMtx`);
//! lock order is read, then write. `mb->orig_size` uses `sizeof(ESockDescriptor)` (the erts
//! prefix) plus the resource head and monitors block.

use super::raw;
use super::{A, Env, Kind, ReqView, Requestor, atom, state_bits};
use arinsal_nif::ErlNifEnv;
use arinsal_term::Term;
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::mem::size_of;

/// `ErlNifPid`: `{ERL_NIF_TERM pid}`, `am_undefined` when unset (`enif_set_pid_undefined`).
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ErlNifPid {
    pub pid: Term,
}

/// `ErlDrvMonitor` / `ErlNifMonitor`: `sizeof(void *)*4`.
#[repr(C)]
pub(crate) struct ErlNifMonitor {
    pub data: [u8; size_of::<*mut c_void>() * 4],
}

/// Public `ErlNifBinary`.
pub(crate) use arinsal_nif::ErlNifBinary;

/// `BOOLEAN_T` in socket_int.h.
pub(crate) type BooleanT = i32;
/// `SOCKET` / `HANDLE` on Unix.
pub(crate) type Socket = i32;
/// `ESOCK_COUNTER_SIZE` default 64.
pub(crate) type ESockCounter = u64;

/// `INVALID_SOCKET` / `INVALID_HANDLE`.
pub(crate) const INVALID_SOCKET: Socket = -1;
/// `ESOCK_DESC_PATTERN_CREATED`.
pub(crate) const PATTERN_CREATED: u32 = 0x0303_0303;
/// `ESOCK_DESC_PATTERN_DTOR`.
pub(crate) const PATTERN_DTOR: u32 = 0xC0C0_C0C0;
/// `ESOCK_RECV_BUFFER_SIZE_DEFAULT`.
pub(crate) const RECV_BUFFER_SIZE_DEFAULT: usize = 8 * 1024;
/// `ESOCK_RECV_BUFFER_SIZE_MIN`.
pub(crate) const RECV_BUFFER_SIZE_MIN: usize = 1;
/// `ESOCK_RECV_CTRL_BUFFER_SIZE_DEFAULT`.
pub(crate) const RECV_CTRL_BUFFER_SIZE_DEFAULT: usize = 1024;
/// `ESOCK_SEND_CTRL_BUFFER_SIZE_DEFAULT`.
pub(crate) const SEND_CTRL_BUFFER_SIZE_DEFAULT: usize = 1024;

/// `ESockMonitor`.
#[repr(C)]
pub(crate) struct ESockMonitor {
    pub mon: ErlNifMonitor,
    pub is_active: BooleanT,
}

/// `ESockRequestor`.
#[repr(C)]
pub(crate) struct ESockRequestor {
    pub pid: ErlNifPid,
    pub mon: ESockMonitor,
    pub env: *mut ErlNifEnv,
    pub r#ref: Term,
    pub sock: Socket,
    pub data_p: *mut c_void,
}

/// `ESockRequestQueueElement`.
#[repr(C)]
pub(crate) struct ESockRequestQueueElement {
    pub next_p: *mut ESockRequestQueueElement,
    pub data: ESockRequestor,
}

/// `ESockRequestQueue`.
#[repr(C)]
pub(crate) struct ESockRequestQueue {
    pub first: *mut ESockRequestQueueElement,
    pub last: *mut ESockRequestQueueElement,
}

/// `ESockMeta`.
#[repr(C)]
pub(crate) struct ESockMeta {
    pub env: *mut ErlNifEnv,
    pub r#ref: Term,
}

/// `ESockSendfileCounters`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct ESockSendfileCounters {
    pub cnt: ESockCounter,
    pub byte_cnt: ESockCounter,
    pub fails: ESockCounter,
    pub max: ESockCounter,
    pub max_cnt: ESockCounter,
    pub pkg: ESockCounter,
    pub pkg_max: ESockCounter,
    pub tries: ESockCounter,
    pub waits: ESockCounter,
}

/// Unix `ESockDescriptor` with `HAVE_SENDFILE`.
#[repr(C)]
pub struct ESockDescriptor {
    pub(crate) pattern: UnsafeCell<u32>,
    pub(crate) domain: i32,
    pub(crate) type_: i32,
    pub(crate) protocol: i32,
    pub(crate) write_mtx: *mut raw::ErlNifMutex,
    pub(crate) write_state: UnsafeCell<u32>,
    pub(crate) current_writer: UnsafeCell<ESockRequestor>,
    pub(crate) current_writer_p: UnsafeCell<*mut ESockRequestor>,
    pub(crate) writers_q: UnsafeCell<ESockRequestQueue>,
    pub(crate) write_pkg_cnt: UnsafeCell<ESockCounter>,
    pub(crate) write_pkg_max: UnsafeCell<ESockCounter>,
    pub(crate) write_pkg_max_cnt: UnsafeCell<ESockCounter>,
    pub(crate) write_byte_cnt: UnsafeCell<ESockCounter>,
    pub(crate) write_tries: UnsafeCell<ESockCounter>,
    pub(crate) write_waits: UnsafeCell<ESockCounter>,
    pub(crate) write_fails: UnsafeCell<ESockCounter>,
    pub(crate) sendfile_handle: UnsafeCell<Socket>,
    pub(crate) sendfile_counters_p: UnsafeCell<*mut ESockSendfileCounters>,
    pub(crate) connector: UnsafeCell<ESockRequestor>,
    pub(crate) connector_p: UnsafeCell<*mut ESockRequestor>,
    pub(crate) w_ctrl_sz: UnsafeCell<usize>,
    pub(crate) meta: UnsafeCell<ESockMeta>,
    pub(crate) read_mtx: *mut raw::ErlNifMutex,
    pub(crate) read_state: UnsafeCell<u32>,
    pub(crate) current_reader: UnsafeCell<ESockRequestor>,
    pub(crate) current_reader_p: UnsafeCell<*mut ESockRequestor>,
    pub(crate) buf: UnsafeCell<ErlNifBinary>,
    pub(crate) readers_q: UnsafeCell<ESockRequestQueue>,
    pub(crate) read_pkg_cnt: UnsafeCell<ESockCounter>,
    pub(crate) read_pkg_max: UnsafeCell<ESockCounter>,
    pub(crate) read_pkg_max_cnt: UnsafeCell<ESockCounter>,
    pub(crate) read_byte_cnt: UnsafeCell<ESockCounter>,
    pub(crate) read_tries: UnsafeCell<ESockCounter>,
    pub(crate) read_waits: UnsafeCell<ESockCounter>,
    pub(crate) read_fails: UnsafeCell<ESockCounter>,
    pub(crate) current_acceptor: UnsafeCell<ESockRequestor>,
    pub(crate) current_acceptor_p: UnsafeCell<*mut ESockRequestor>,
    pub(crate) acceptors_q: UnsafeCell<ESockRequestQueue>,
    pub(crate) acc_success: UnsafeCell<ESockCounter>,
    pub(crate) acc_tries: UnsafeCell<ESockCounter>,
    pub(crate) acc_waits: UnsafeCell<ESockCounter>,
    pub(crate) acc_fails: UnsafeCell<ESockCounter>,
    pub(crate) r_buf_sz: UnsafeCell<usize>,
    pub(crate) r_num: UnsafeCell<u32>,
    pub(crate) r_num_cnt: UnsafeCell<u32>,
    pub(crate) r_ctrl_sz: UnsafeCell<usize>,
    pub(crate) closer_pid: UnsafeCell<ErlNifPid>,
    pub(crate) closer_mon: UnsafeCell<ESockMonitor>,
    pub(crate) close_env: UnsafeCell<*mut ErlNifEnv>,
    pub(crate) close_ref: UnsafeCell<Term>,
    pub(crate) iow: UnsafeCell<BooleanT>,
    pub(crate) ctrl_pid: UnsafeCell<ErlNifPid>,
    pub(crate) ctrl_mon: UnsafeCell<ESockMonitor>,
    pub(crate) sock: UnsafeCell<Socket>,
    pub(crate) orig_fd: Socket,
    pub(crate) close_on_close: BooleanT,
    pub(crate) select_read: UnsafeCell<BooleanT>,
    pub(crate) dbg: UnsafeCell<BooleanT>,
    pub(crate) use_reg: UnsafeCell<BooleanT>,
}

/// `sizeof(ESockDescriptor)` used as `enif_alloc_resource` `data_sz`.
pub const ESOCK_DESCRIPTOR_SIZE: usize = size_of::<ESockDescriptor>();

/// The socket resource payload. Same type as [`ESockDescriptor`].
pub(crate) type Handle = ESockDescriptor;

impl ESockDescriptor {
    /// `MLOCK(descP->readMtx)`.
    pub(crate) fn lock_read(&self) -> DescLock<'_> {
        raw::mlock(self.read_mtx);
        DescLock {
            read: true,
            write: false,
            desc: self,
        }
    }

    /// `MLOCK(descP->writeMtx)`.
    pub(crate) fn lock_write(&self) -> DescLock<'_> {
        raw::mlock(self.write_mtx);
        DescLock {
            read: false,
            write: true,
            desc: self,
        }
    }

    /// Lock order: `readMtx`, `writeMtx`.
    pub(crate) fn lock_both(&self) -> DescLock<'_> {
        raw::mlock(self.read_mtx);
        raw::mlock(self.write_mtx);
        DescLock {
            read: true,
            write: true,
            desc: self,
        }
    }

    /// `descP->writeState |= ESOCK_STATE_CONNECTED` of `essio_open_with_fd`. The open
    /// functions write the descriptor before it is returned to Erlang, when no other thread
    /// can reach it, so erts takes neither `readMtx` nor `writeMtx` there.
    pub(crate) fn open_set_connected(&self) {
        let state = raw::read_u32(&self.write_state);
        raw::write_u32(&self.write_state, state | super::state_bits::CONNECTED);
    }
    /// `MONP(..., &descP->ctrlPid, &descP->ctrlMon)` of the open functions, unlocked as
    /// [`Self::open_set_connected`].
    pub(crate) fn open_ctrl_pid(&self) -> Option<ErlNifPid> {
        raw::load_pid(&self.ctrl_pid)
    }
    pub(crate) fn open_set_ctrl_mon(&self, mon: Option<u64>) {
        raw::store_monitor(&self.ctrl_mon, mon);
    }
    /// The inherited fields `essio_accept_accepted` copies into the new, unpublished
    /// descriptor while it holds the listening descriptor's `writeMtx`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn accept_inherit(
        &self,
        r_buf_sz: usize,
        r_num: u32,
        r_ctrl_sz: usize,
        w_ctrl_sz: usize,
        iow: bool,
        dbg: bool,
        use_reg: bool,
    ) {
        raw::write_usize(&self.r_buf_sz, r_buf_sz);
        raw::write_u32(&self.r_num, r_num);
        raw::write_u32(&self.r_num_cnt, 0);
        raw::write_usize(&self.r_ctrl_sz, r_ctrl_sz);
        raw::write_usize(&self.w_ctrl_sz, w_ctrl_sz);
        raw::write_i32(&self.iow, i32::from(iow));
        raw::write_i32(&self.dbg, i32::from(dbg));
        raw::write_i32(&self.use_reg, i32::from(use_reg));
    }
    /// `accDescP->ctrlPid = pid` of `essio_accept_accepted`, unlocked as
    /// [`Self::open_set_connected`].
    pub(crate) fn open_set_ctrl_pid(&self, pid: &ErlNifPid) {
        raw::store_pid(&self.ctrl_pid, Some(pid));
    }
    /// `descP->useReg` read by the open functions, unlocked as [`Self::open_set_connected`].
    pub(crate) fn open_use_reg(&self) -> bool {
        raw::read_i32(&self.use_reg) != 0
    }

    /// `descP->domain` as the OTP atom name.
    /// `descP`: the descriptor is the resource data.
    pub(crate) fn data(&self) -> *mut c_void {
        std::ptr::from_ref(self).cast_mut().cast()
    }
    /// `enif_make_resource(env, descP)`.
    pub(crate) fn make_resource(&self, env: Env) -> Term {
        arinsal_nif::enif_make_resource(env, self.data())
    }

    pub(crate) fn domain_name(&self) -> A {
        match self.domain {
            libc::AF_INET => A::inet,
            libc::AF_INET6 => A::inet6,
            libc::AF_UNIX => A::local,
            _ => A::inet,
        }
    }

    /// `descP->type` as the OTP atom name.
    pub(crate) fn type_name(&self) -> A {
        match self.type_ {
            libc::SOCK_STREAM => A::stream,
            libc::SOCK_DGRAM => A::dgram,
            libc::SOCK_SEQPACKET => A::seqpacket,
            libc::SOCK_RAW => A::raw,
            _ => A::stream,
        }
    }

    /// `esock_socket_info_ctype`.
    // Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_socket_info_ctype), OTP-29.1.1.
    pub(crate) fn ctype(&self, env: Env) -> Term {
        if self.orig_fd != INVALID_SOCKET {
            if self.close_on_close != 0 {
                let items = [
                    super::mk_atom(env, "fromfd"),
                    arinsal_nif::enif_make_int(env, self.orig_fd),
                ];
                super::mk_tuple(env, &items)
            } else {
                super::mk_atom(env, "fromfd")
            }
        } else {
            super::mk_atom(env, "normal")
        }
    }
}

impl Drop for ESockDescriptor {
    /// `esock_dtor`: `essio_dtor` then destroy the erts mutexes.
    fn drop(&mut self) {
        super::lifecycle::dtor(self);
        raw::destroy_mutexes(self);
    }
}

/// A held `readMtx` and/or `writeMtx`. Field access is the erts split: read-side fields
/// need `readMtx`, write-side fields need `writeMtx`, and closer/ctrl/sock need both to write.
pub(crate) struct DescLock<'a> {
    read: bool,
    write: bool,
    desc: &'a ESockDescriptor,
}

impl Drop for DescLock<'_> {
    /// `MUNLOCK(descP->writeMtx)` / `MUNLOCK(descP->readMtx)`.
    fn drop(&mut self) {
        if self.write {
            raw::munlock(self.desc.write_mtx);
        }
        if self.read {
            raw::munlock(self.desc.read_mtx);
        }
    }
}

impl DescLock<'_> {
    fn has_read(&self) -> bool {
        self.read
    }
    fn has_write(&self) -> bool {
        self.write
    }
    fn has_both(&self) -> bool {
        self.has_read() && self.has_write()
    }

    pub(crate) fn read_state(&self) -> u32 {
        debug_assert!(self.has_read() || self.has_write());
        raw::read_u32(&self.desc.read_state)
    }
    pub(crate) fn set_read_state(&mut self, value: u32) {
        debug_assert!(self.has_read());
        raw::write_u32(&self.desc.read_state, value);
    }
    pub(crate) fn or_read_state(&mut self, bits: u32) {
        let value = self.read_state() | bits;
        self.set_read_state(value);
    }
    pub(crate) fn and_read_state(&mut self, bits: u32) {
        let value = self.read_state() & bits;
        self.set_read_state(value);
    }
    pub(crate) fn write_state(&self) -> u32 {
        debug_assert!(self.has_write() || self.has_read());
        raw::read_u32(&self.desc.write_state)
    }
    pub(crate) fn set_write_state(&mut self, value: u32) {
        debug_assert!(self.has_write());
        raw::write_u32(&self.desc.write_state, value);
    }
    pub(crate) fn or_write_state(&mut self, bits: u32) {
        let value = self.write_state() | bits;
        self.set_write_state(value);
    }
    pub(crate) fn and_write_state(&mut self, bits: u32) {
        let value = self.write_state() & bits;
        self.set_write_state(value);
    }

    /// `descP->sock`, `INVALID_SOCKET` once closed.
    pub(crate) fn sock_fd(&self) -> i32 {
        raw::read_i32(&self.desc.sock)
    }
    /// `descP->domain`. Read only by the `SO_PROTOCOL` getopt, which is Linux-only.
    #[cfg(target_os = "linux")]
    pub(crate) fn domain(&self) -> i32 {
        self.desc.domain
    }
    pub(crate) fn sock(&self) -> Option<i32> {
        let fd = raw::read_i32(&self.desc.sock);
        (fd != INVALID_SOCKET).then_some(fd)
    }
    /// `MUNLOCK(writeMtx); MUNLOCK(readMtx); f(); MLOCK(readMtx); MLOCK(writeMtx)`: the
    /// window `esock_close_socket` opens around a blocking `close(2)`.
    pub(crate) fn unlocked<R>(&mut self, f: impl FnOnce() -> R) -> R {
        debug_assert!(self.has_both());
        raw::munlock(self.desc.write_mtx);
        raw::munlock(self.desc.read_mtx);
        let result = f();
        raw::mlock(self.desc.read_mtx);
        raw::mlock(self.desc.write_mtx);
        result
    }
    pub(crate) fn take_sock(&mut self) -> Option<i32> {
        debug_assert!(self.has_both());
        let fd = self.sock();
        raw::write_i32(&self.desc.sock, INVALID_SOCKET);
        fd
    }
    pub(crate) fn open_sock(&self, state: u32) -> Option<i32> {
        self.sock().filter(|_| state_bits::is_open(state))
    }

    pub(crate) fn ctrl_pid(&self) -> Option<ErlNifPid> {
        raw::load_pid(&self.desc.ctrl_pid)
    }
    pub(crate) fn set_ctrl_pid(&mut self, pid: Option<&ErlNifPid>) {
        debug_assert!(self.has_both());
        raw::store_pid(&self.desc.ctrl_pid, pid);
    }
    pub(crate) fn ctrl_mon(&self) -> Option<u64> {
        raw::load_monitor(&self.desc.ctrl_mon)
    }
    pub(crate) fn set_ctrl_mon(&mut self, mon: Option<u64>) {
        debug_assert!(self.has_both());
        raw::store_monitor(&self.desc.ctrl_mon, mon);
    }
    pub(crate) fn take_ctrl_mon(&mut self) -> Option<u64> {
        let mon = self.ctrl_mon();
        self.set_ctrl_mon(None);
        mon
    }

    pub(crate) fn closer(&self) -> Option<ErlNifPid> {
        raw::load_pid(&self.desc.closer_pid)
    }
    pub(crate) fn set_closer(&mut self, pid: Option<&ErlNifPid>) {
        debug_assert!(self.has_both());
        raw::store_pid(&self.desc.closer_pid, pid);
    }
    pub(crate) fn closer_mon(&self) -> Option<u64> {
        raw::load_monitor(&self.desc.closer_mon)
    }
    pub(crate) fn set_closer_mon(&mut self, mon: Option<u64>) {
        debug_assert!(self.has_both());
        raw::store_monitor(&self.desc.closer_mon, mon);
    }
    pub(crate) fn take_closer_mon(&mut self) -> Option<u64> {
        let mon = self.closer_mon();
        self.set_closer_mon(None);
        mon
    }
    /// `descP->closeEnv`.
    pub(crate) fn close_env(&self) -> Env {
        raw::read_env(&self.desc.close_env)
    }
    /// `descP->closeRef`, a term of `closeEnv`.
    pub(crate) fn close_ref(&self) -> Term {
        raw::read_term(&self.desc.close_ref)
    }
    /// `descP->closeEnv = esock_alloc_env(..); descP->closeRef = MKREF(descP->closeEnv)`.
    pub(crate) fn alloc_close_ref(&mut self) -> Term {
        debug_assert!(self.has_both());
        let env = arinsal_nif::enif_alloc_env();
        let close_ref = arinsal_nif::enif_make_ref(env);
        raw::write_env(&self.desc.close_env, env);
        raw::write_term(&self.desc.close_ref, close_ref);
        close_ref
    }
    /// `descP->closeEnv = NULL; descP->closeRef = esock_atom_undefined`, after the env was
    /// handed to `esock_send_msg` or freed.
    pub(crate) fn forget_close_env(&mut self) {
        debug_assert!(self.has_both());
        raw::write_env(&self.desc.close_env, std::ptr::null_mut());
        raw::write_term(&self.desc.close_ref, raw::atom_undefined());
    }

    fn requestor(
        &self,
        kind: Kind,
    ) -> (
        &UnsafeCell<ESockRequestor>,
        &UnsafeCell<*mut ESockRequestor>,
    ) {
        match kind {
            Kind::Writer => {
                debug_assert!(self.has_write());
                (&self.desc.current_writer, &self.desc.current_writer_p)
            }
            Kind::Reader => {
                debug_assert!(self.has_read());
                (&self.desc.current_reader, &self.desc.current_reader_p)
            }
            Kind::Acceptor => {
                debug_assert!(self.has_read());
                (&self.desc.current_acceptor, &self.desc.current_acceptor_p)
            }
        }
    }
    /// `descP->current{Writer,Reader,Acceptor}P`, read in place.
    pub(crate) fn current(&self, kind: Kind) -> Option<ReqView> {
        let (requestor, pointer) = self.requestor(kind);
        raw::view_current(requestor, pointer)
    }
    /// Install `requestor` as the current one (`currentXP = &currentX`), or, with `None`,
    /// `esock_requestor_release` it and clear the pointer.
    pub(crate) fn set_current(&mut self, kind: Kind, requestor: Option<Requestor>) {
        let sock = raw::read_i32(&self.desc.sock);
        let (slot, pointer) = self.requestor(kind);
        raw::store_current(slot, pointer, requestor, sock);
    }
    /// Move the current requestor out (`currentXP = NULL`); the caller owns its env.
    pub(crate) fn take_current(&mut self, kind: Kind) -> Option<Requestor> {
        let (slot, pointer) = self.requestor(kind);
        raw::take_current(slot, pointer)
    }
    /// `enif_clear_env(currentX.env); currentX.ref = CP_TERM(currentX.env, ref)`.
    pub(crate) fn set_current_ref(&mut self, kind: Kind, reference: Term) {
        let (slot, _) = self.requestor(kind);
        raw::set_requestor_ref(slot, reference);
    }
    /// `currentX.mon`.
    pub(crate) fn set_current_mon(&mut self, kind: Kind, mon: Option<u64>) {
        let (slot, _) = self.requestor(kind);
        raw::set_requestor_mon(slot, mon);
    }
    pub(crate) fn current_writer(&self) -> Option<ReqView> {
        self.current(Kind::Writer)
    }
    pub(crate) fn current_reader(&self) -> Option<ReqView> {
        self.current(Kind::Reader)
    }
    pub(crate) fn current_acceptor(&self) -> Option<ReqView> {
        self.current(Kind::Acceptor)
    }
    pub(crate) fn connector(&self) -> Option<ReqView> {
        debug_assert!(self.has_write());
        raw::view_current(&self.desc.connector, &self.desc.connector_p)
    }
    pub(crate) fn set_connector(&mut self, requestor: Option<Requestor>) {
        debug_assert!(self.has_write());
        raw::store_current(
            &self.desc.connector,
            &self.desc.connector_p,
            requestor,
            raw::read_i32(&self.desc.sock),
        );
    }
    pub(crate) fn take_connector(&mut self) -> Option<Requestor> {
        debug_assert!(self.has_write());
        raw::take_current(&self.desc.connector, &self.desc.connector_p)
    }

    fn queue(&self, kind: Kind) -> *mut ESockRequestQueue {
        match kind {
            Kind::Writer => {
                debug_assert!(self.has_write());
                self.desc.writers_q.get()
            }
            Kind::Reader => {
                debug_assert!(self.has_read());
                self.desc.readers_q.get()
            }
            Kind::Acceptor => {
                debug_assert!(self.has_read());
                self.desc.acceptors_q.get()
            }
        }
    }
    pub(crate) fn queue_len(&self, kind: Kind) -> usize {
        raw::queue_len(self.queue(kind))
    }

    /// `esock_{acceptor,writer,reader}_search4pid`.
    pub(crate) fn search4pid(&self, kind: Kind, pid: &ErlNifPid) -> bool {
        raw::queue_search(self.queue(kind), pid)
    }
    /// `esock_{acceptor,writer,reader}_push`: monitor `pid` and queue it with a copy of
    /// `reference` in a new env.
    pub(crate) fn push(
        &mut self,
        env: Env,
        h: &Handle,
        kind: Kind,
        pid: &ErlNifPid,
        reference: Term,
    ) {
        let mon = super::monitor_process(env, h, pid);
        raw::queue_push(
            self.queue(kind),
            Requestor::new(*pid, mon, reference),
            raw::read_i32(&self.desc.sock),
        );
    }
    /// `esock_{acceptor,writer,reader}_pop` into the current slot.
    pub(crate) fn pop(&mut self, kind: Kind) -> bool {
        let next = raw::queue_pop(self.queue(kind));
        let popped = next.is_some();
        self.set_current(kind, next);
        popped
    }
    /// `qpop`: the first queued requestor, owned by the caller.
    pub(crate) fn qpop(&mut self, kind: Kind) -> Option<Requestor> {
        raw::queue_pop(self.queue(kind))
    }
    /// `esock_{acceptor,writer,reader}_unqueue`.
    pub(crate) fn unqueue(
        &mut self,
        env: Env,
        h: &Handle,
        kind: Kind,
        reference: Option<Term>,
        pid: &ErlNifPid,
    ) -> bool {
        match raw::queue_unqueue(self.queue(kind), pid, reference) {
            Some(req) => {
                super::demonitor_process(env, h, req.mon);
                true
            }
            None => false,
        }
    }

    pub(crate) fn r_num_cnt(&self) -> u32 {
        debug_assert!(self.has_read());
        raw::read_u32(&self.desc.r_num_cnt)
    }
    pub(crate) fn set_r_num_cnt(&mut self, value: u32) {
        debug_assert!(self.has_read());
        raw::write_u32(&self.desc.r_num_cnt, value);
    }
    pub(crate) fn r_num(&self) -> u32 {
        debug_assert!(self.has_read());
        raw::read_u32(&self.desc.r_num)
    }
    pub(crate) fn set_r_num(&mut self, value: u32) {
        debug_assert!(self.has_read());
        raw::write_u32(&self.desc.r_num, value);
    }
    pub(crate) fn r_buf_sz(&self) -> usize {
        debug_assert!(self.has_read());
        raw::read_usize(&self.desc.r_buf_sz)
    }
    pub(crate) fn set_r_buf_sz(&mut self, value: usize) {
        debug_assert!(self.has_read());
        raw::write_usize(&self.desc.r_buf_sz, value);
    }
    pub(crate) fn r_ctrl_sz(&self) -> usize {
        debug_assert!(self.has_read());
        raw::read_usize(&self.desc.r_ctrl_sz)
    }
    pub(crate) fn set_r_ctrl_sz(&mut self, value: usize) {
        debug_assert!(self.has_read());
        raw::write_usize(&self.desc.r_ctrl_sz, value);
    }
    pub(crate) fn w_ctrl_sz(&self) -> usize {
        debug_assert!(self.has_write());
        raw::read_usize(&self.desc.w_ctrl_sz)
    }
    pub(crate) fn set_w_ctrl_sz(&mut self, value: usize) {
        debug_assert!(self.has_write());
        raw::write_usize(&self.desc.w_ctrl_sz, value);
    }
    pub(crate) fn dbg(&self) -> bool {
        raw::read_i32(&self.desc.dbg) != 0
    }
    pub(crate) fn set_dbg(&mut self, value: bool) {
        debug_assert!(self.has_write());
        raw::write_i32(&self.desc.dbg, i32::from(value));
    }
    pub(crate) fn iow(&self) -> bool {
        raw::read_i32(&self.desc.iow) != 0
    }
    pub(crate) fn set_iow(&mut self, value: bool) {
        debug_assert!(self.has_write());
        raw::write_i32(&self.desc.iow, i32::from(value));
    }
    pub(crate) fn select_read(&self) -> bool {
        raw::read_i32(&self.desc.select_read) != 0
    }
    pub(crate) fn set_select_read(&mut self, value: bool) {
        debug_assert!(self.has_read());
        raw::write_i32(&self.desc.select_read, i32::from(value));
    }
    pub(crate) fn use_reg(&self) -> bool {
        raw::read_i32(&self.desc.use_reg) != 0
    }
    pub(crate) fn set_use_reg(&mut self, value: bool) {
        debug_assert!(self.has_write());
        raw::write_i32(&self.desc.use_reg, i32::from(value));
    }
    pub(crate) fn meta(&self, env: Env) -> Term {
        debug_assert!(self.has_write());
        raw::load_meta(&self.desc.meta, env)
    }
    pub(crate) fn set_meta(&mut self, value: Term) {
        debug_assert!(self.has_write());
        raw::store_meta(&self.desc.meta, value);
    }
    pub(crate) fn clear_meta(&mut self) {
        debug_assert!(self.has_write());
        raw::clear_meta(&self.desc.meta);
    }

    pub(crate) fn recv_alloc_buf(&mut self, size: usize) -> bool {
        debug_assert!(self.has_read());
        raw::recv_alloc_buf(&self.desc.buf, size)
    }
    pub(crate) fn recv_buf_ptr(&self) -> (*mut u8, usize) {
        debug_assert!(self.has_read());
        raw::recv_buf_ptr(&self.desc.buf)
    }
    pub(crate) fn recv_create_bin(&mut self, size: usize) -> Option<ErlNifBinary> {
        debug_assert!(self.has_read());
        raw::recv_create_bin(&self.desc.buf, size)
    }

    pub(crate) fn sendfile_handle(&self) -> Option<i32> {
        debug_assert!(self.has_write());
        let fd = raw::read_i32(&self.desc.sendfile_handle);
        (fd != INVALID_SOCKET).then_some(fd)
    }
    pub(crate) fn set_sendfile_handle(&mut self, fd: Option<i32>) {
        debug_assert!(self.has_write());
        if let Some(prev) = self.sendfile_handle() {
            raw::close_fd(prev);
        }
        raw::write_i32(&self.desc.sendfile_handle, fd.unwrap_or(INVALID_SOCKET));
    }
    pub(crate) fn take_sendfile_handle(&mut self) -> Option<i32> {
        let fd = self.sendfile_handle();
        raw::write_i32(&self.desc.sendfile_handle, INVALID_SOCKET);
        fd
    }

    /// `descP->sendfileCountersP`, allocated on first use (`MALLOC` +
    /// `initESockSendfileCounters`); covered by `writeMtx`.
    pub(crate) fn sendfile_counters(&mut self) -> &mut ESockSendfileCounters {
        debug_assert!(self.has_write());
        raw::sendfile_counters(&self.desc.sendfile_counters_p)
    }
    /// The sendfile counters, `None` until the first sendfile.
    pub(crate) fn sendfile_counters_view(&self) -> Option<ESockSendfileCounters> {
        debug_assert!(self.has_write());
        raw::sendfile_counters_view(&self.desc.sendfile_counters_p)
    }
    pub(crate) fn reset_write_pkg_max_cnt(&mut self) {
        debug_assert!(self.has_write());
        raw::write_u64(&self.desc.write_pkg_max_cnt, 0);
    }

    pub(crate) fn add_write_tries(&mut self, n: u64) {
        debug_assert!(self.has_write());
        raw::add_u64(&self.desc.write_tries, n);
    }
    pub(crate) fn add_write_waits(&mut self, n: u64) {
        debug_assert!(self.has_write());
        raw::add_u64(&self.desc.write_waits, n);
    }
    pub(crate) fn add_write_fails(&mut self, n: u64) {
        debug_assert!(self.has_write());
        raw::add_u64(&self.desc.write_fails, n);
    }
    pub(crate) fn add_write_pkg(&mut self, n: u64) {
        debug_assert!(self.has_write());
        raw::add_u64(&self.desc.write_pkg_cnt, n);
    }
    pub(crate) fn add_write_byte(&mut self, n: u64) {
        debug_assert!(self.has_write());
        raw::add_u64(&self.desc.write_byte_cnt, n);
    }
    pub(crate) fn add_write_pkg_max_cnt(&mut self, n: u64) {
        debug_assert!(self.has_write());
        raw::add_u64(&self.desc.write_pkg_max_cnt, n);
    }
    pub(crate) fn finish_write_pkg_max(&mut self) {
        debug_assert!(self.has_write());
        let cnt = raw::read_u64(&self.desc.write_pkg_max_cnt);
        let max = raw::read_u64(&self.desc.write_pkg_max);
        if cnt > max {
            raw::write_u64(&self.desc.write_pkg_max, cnt);
        }
        raw::write_u64(&self.desc.write_pkg_max_cnt, 0);
    }
    #[allow(dead_code)]
    pub(crate) fn write_tries(&self) -> u64 {
        raw::read_u64(&self.desc.write_tries)
    }
    #[allow(dead_code)]
    pub(crate) fn write_waits(&self) -> u64 {
        raw::read_u64(&self.desc.write_waits)
    }
    #[allow(dead_code)]
    pub(crate) fn write_fails(&self) -> u64 {
        raw::read_u64(&self.desc.write_fails)
    }
    #[allow(dead_code)]
    pub(crate) fn write_pkg(&self) -> u64 {
        raw::read_u64(&self.desc.write_pkg_cnt)
    }
    #[allow(dead_code)]
    pub(crate) fn write_byte(&self) -> u64 {
        raw::read_u64(&self.desc.write_byte_cnt)
    }
    pub(crate) fn add_read_tries(&mut self, n: u64) {
        debug_assert!(self.has_read());
        raw::add_u64(&self.desc.read_tries, n);
    }
    pub(crate) fn add_read_fails(&mut self, n: u64) {
        debug_assert!(self.has_read());
        raw::add_u64(&self.desc.read_fails, n);
    }
    pub(crate) fn add_read_pkg(&mut self, n: u64) {
        debug_assert!(self.has_read());
        raw::add_u64(&self.desc.read_pkg_cnt, n);
    }
    pub(crate) fn add_read_byte(&mut self, n: u64) {
        debug_assert!(self.has_read());
        raw::add_u64(&self.desc.read_byte_cnt, n);
    }
    pub(crate) fn add_read_pkg_max_cnt(&mut self, n: u64) {
        debug_assert!(self.has_read());
        raw::add_u64(&self.desc.read_pkg_max_cnt, n);
    }
    pub(crate) fn finish_read_pkg_max(&mut self) {
        debug_assert!(self.has_read());
        let cnt = raw::read_u64(&self.desc.read_pkg_max_cnt);
        let max = raw::read_u64(&self.desc.read_pkg_max);
        if cnt > max {
            raw::write_u64(&self.desc.read_pkg_max, cnt);
        }
        raw::write_u64(&self.desc.read_pkg_max_cnt, 0);
    }
    pub(crate) fn bump_read_pkg_max(&mut self, size: u64) {
        debug_assert!(self.has_read());
        let max = raw::read_u64(&self.desc.read_pkg_max);
        if size > max {
            raw::write_u64(&self.desc.read_pkg_max, size);
        }
    }
    pub(crate) fn set_pattern(&mut self, value: u32) {
        raw::write_u32(&self.desc.pattern, value);
    }
    pub(crate) fn add_acc_tries(&mut self, n: u64) {
        debug_assert!(self.has_read());
        raw::add_u64(&self.desc.acc_tries, n);
    }
    pub(crate) fn add_acc_fails(&mut self, n: u64) {
        debug_assert!(self.has_read());
        raw::add_u64(&self.desc.acc_fails, n);
    }
    pub(crate) fn add_acc_waits(&mut self, n: u64) {
        debug_assert!(self.has_read());
        raw::add_u64(&self.desc.acc_waits, n);
    }
    pub(crate) fn add_acc_success(&mut self, n: u64) {
        debug_assert!(self.has_read());
        raw::add_u64(&self.desc.acc_success, n);
    }
    /// `esock_socket_info_counters`.
    // Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_socket_info_counters),
    // OTP-29.1.1.
    pub(crate) fn counters_term(&self, env: Env) -> Term {
        debug_assert!(self.has_both());
        let d = &self.desc;
        let keys = [
            A::read_byte,
            A::read_fails,
            A::read_pkg,
            A::read_pkg_max,
            A::read_tries,
            A::read_waits,
            A::write_byte,
            A::write_fails,
            A::write_pkg,
            A::write_pkg_max,
            A::write_tries,
            A::write_waits,
            A::acc_success,
            A::acc_fails,
            A::acc_tries,
            A::acc_waits,
        ];
        let vals = [
            &d.read_byte_cnt,
            &d.read_fails,
            &d.read_pkg_cnt,
            &d.read_pkg_max,
            &d.read_tries,
            &d.read_waits,
            &d.write_byte_cnt,
            &d.write_fails,
            &d.write_pkg_cnt,
            &d.write_pkg_max,
            &d.write_tries,
            &d.write_waits,
            &d.acc_success,
            &d.acc_fails,
            &d.acc_tries,
            &d.acc_waits,
        ]
        .map(|field| arinsal_nif::enif_make_uint64(env, raw::read_u64(field)));
        let cnts = super::socket_util::mk_map(env, &keys, &vals);
        let Some(c) = self.sendfile_counters_view() else {
            return cnts;
        };
        let sf_keys = [
            A::sendfile,
            A::sendfile_byte,
            A::sendfile_fails,
            A::sendfile_max,
            A::sendfile_pkg,
            A::sendfile_pkg_max,
            A::sendfile_tries,
            A::sendfile_waits,
        ];
        let sf_vals = [
            c.cnt, c.byte_cnt, c.fails, c.max, c.pkg, c.pkg_max, c.tries, c.waits,
        ];
        let mut cnts = cnts;
        for (key, val) in sf_keys.iter().zip(sf_vals) {
            let mut m = Term::NIL;
            let put = arinsal_nif::enif_make_map_put(
                env,
                cnts,
                atom(*key),
                arinsal_nif::enif_make_uint64(env, val),
                &mut m,
            );
            debug_assert!(put != 0);
            cnts = m;
        }
        cnts
    }
}

/// `esock_alloc_descriptor` plus domain/type/protocol and the open options.
#[allow(clippy::too_many_arguments)]
pub(crate) fn alloc(
    sock: i32,
    domain: i32,
    type_: i32,
    protocol: i32,
    orig_fd: i32,
    close_on_close: bool,
    dbg: bool,
    use_reg: bool,
) -> ESockDescriptor {
    let desc = ESockDescriptor {
        pattern: UnsafeCell::new(PATTERN_CREATED),
        domain,
        type_,
        protocol,
        write_mtx: raw::mcreate(c"esock.w"),
        write_state: UnsafeCell::new(0),
        current_writer: UnsafeCell::new(raw::requestor_init()),
        current_writer_p: UnsafeCell::new(std::ptr::null_mut()),
        writers_q: UnsafeCell::new(ESockRequestQueue {
            first: std::ptr::null_mut(),
            last: std::ptr::null_mut(),
        }),
        write_pkg_cnt: UnsafeCell::new(0),
        write_pkg_max: UnsafeCell::new(0),
        write_pkg_max_cnt: UnsafeCell::new(0),
        write_byte_cnt: UnsafeCell::new(0),
        write_tries: UnsafeCell::new(0),
        write_waits: UnsafeCell::new(0),
        write_fails: UnsafeCell::new(0),
        sendfile_handle: UnsafeCell::new(INVALID_SOCKET),
        sendfile_counters_p: UnsafeCell::new(std::ptr::null_mut()),
        connector: UnsafeCell::new(raw::requestor_init()),
        connector_p: UnsafeCell::new(std::ptr::null_mut()),
        w_ctrl_sz: UnsafeCell::new(SEND_CTRL_BUFFER_SIZE_DEFAULT),
        meta: UnsafeCell::new(ESockMeta {
            env: arinsal_nif::enif_alloc_env(),
            r#ref: raw::atom_undefined(),
        }),
        read_mtx: raw::mcreate(c"esock.r"),
        read_state: UnsafeCell::new(0),
        current_reader: UnsafeCell::new(raw::requestor_init()),
        current_reader_p: UnsafeCell::new(std::ptr::null_mut()),
        buf: UnsafeCell::new(ErlNifBinary::default()),
        readers_q: UnsafeCell::new(ESockRequestQueue {
            first: std::ptr::null_mut(),
            last: std::ptr::null_mut(),
        }),
        read_pkg_cnt: UnsafeCell::new(0),
        read_pkg_max: UnsafeCell::new(0),
        read_pkg_max_cnt: UnsafeCell::new(0),
        read_byte_cnt: UnsafeCell::new(0),
        read_tries: UnsafeCell::new(0),
        read_waits: UnsafeCell::new(0),
        read_fails: UnsafeCell::new(0),
        current_acceptor: UnsafeCell::new(raw::requestor_init()),
        current_acceptor_p: UnsafeCell::new(std::ptr::null_mut()),
        acceptors_q: UnsafeCell::new(ESockRequestQueue {
            first: std::ptr::null_mut(),
            last: std::ptr::null_mut(),
        }),
        acc_success: UnsafeCell::new(0),
        acc_tries: UnsafeCell::new(0),
        acc_waits: UnsafeCell::new(0),
        acc_fails: UnsafeCell::new(0),
        r_buf_sz: UnsafeCell::new(RECV_BUFFER_SIZE_DEFAULT),
        r_num: UnsafeCell::new(0),
        r_num_cnt: UnsafeCell::new(0),
        r_ctrl_sz: UnsafeCell::new(RECV_CTRL_BUFFER_SIZE_DEFAULT),
        closer_pid: UnsafeCell::new(raw::pid_undefined()),
        closer_mon: UnsafeCell::new(raw::monitor_init()),
        close_env: UnsafeCell::new(std::ptr::null_mut()),
        close_ref: UnsafeCell::new(raw::atom_undefined()),
        iow: UnsafeCell::new(0),
        ctrl_pid: UnsafeCell::new(raw::pid_undefined()),
        ctrl_mon: UnsafeCell::new(raw::monitor_init()),
        sock: UnsafeCell::new(sock),
        orig_fd,
        close_on_close: i32::from(close_on_close),
        select_read: UnsafeCell::new(0),
        dbg: UnsafeCell::new(i32::from(dbg)),
        use_reg: UnsafeCell::new(i32::from(use_reg)),
    };
    debug_assert_eq!(ESOCK_DESCRIPTOR_SIZE, 840);
    desc
}

#[cfg(all(test, unix, target_pointer_width = "64"))]
mod tests {
    use super::{
        ESOCK_DESCRIPTOR_SIZE, ESockDescriptor, ESockMonitor, ESockRequestor, ErlNifBinary,
        ErlNifMonitor, ErlNifPid,
    };
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    fn unix_64_layout_matches_otp_29() {
        assert_eq!(size_of::<ErlNifPid>(), 8);
        assert_eq!(size_of::<ErlNifMonitor>(), 32);
        assert_eq!(size_of::<ErlNifBinary>(), 40);
        assert_eq!(size_of::<ESockMonitor>(), 36);
        assert_eq!(size_of::<ESockRequestor>(), 80);
        assert_eq!(align_of::<ESockDescriptor>(), 8);
        assert_eq!(ESOCK_DESCRIPTOR_SIZE, 840);
        assert_eq!(offset_of!(ESockDescriptor, sendfile_handle), 192);
        assert_eq!(offset_of!(ESockDescriptor, sendfile_counters_p), 200);
        assert_eq!(offset_of!(ESockDescriptor, sock), 812);
    }
}
