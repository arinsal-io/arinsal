//! Local OS ports backed by child processes.
// Port of erts/emulator/beam/io.c, erl_bif_port.c and erts/emulator/sys/unix/sys_drivers.c, OTP-29.1.1.
use crate::Process;
pub(crate) use crate::drv::Port;
use crate::erl_printf::{erts_print, erts_printf_buf, erts_println};
use crate::monitor_link::UnlinkOp;
use crate::proc_create::{MonitorInfo, OriginMonitor};
use crate::process::Message;
use crate::trace::{PortReceive, trace_port_receive};
use crate::{Pid, Scheduler};
use arinsal_term::message::MessageHeapBuilder;
use arinsal_term::ptab::{ERTS_PORT, ErtsPTab};
use arinsal_term::{HeapAlloc, Term, TermBuilder, TermKind, global_atoms};
pub(crate) use raw::PortDataCell;
use std::ffi::CStr;
use std::os::fd::{OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) mod io;
pub(crate) use io::drv_sig::{self, PortOp};
mod raw;
pub(crate) use raw::erts_port_task_schedule;

// Port of erts/emulator/beam/io.c (erts_port_synchronous_ops, erts_port_schedule_all_ops).
pub(crate) static ERTS_PORT_SYNCHRONOUS_OPS: AtomicBool = AtomicBool::new(false);
pub(crate) static ERTS_PORT_SCHEDULE_ALL_OPS: AtomicBool = AtomicBool::new(false);
/// `erts_port_parallelism` (io.c), set by erl_start's `-spp`.
pub(crate) static ERTS_PORT_PARALLELISM: AtomicBool = AtomicBool::new(false);

/// Inspect or move the next local port id for `erts_debug` table tests.
/// Port of erts/emulator/beam/erl_ptab.c:1356-1460 (`erts_ptab_test_next_id`), OTP-29.1.1.
pub(crate) fn test_next_port_id(set: bool, next_id: u64) -> i64 {
    erts_port().erts_ptab_test_next_id(set, next_id)
}

// Port of erts/emulator/beam/io.c (erts_port), OTP-29.1.1.

/// The port identifier table initialized by `erts_init_io`.
#[inline]
pub(crate) fn erts_port() -> &'static ErtsPTab {
    ERTS_PORT.get()
}

/// Retain a live port for a driver operation by identifier.
// Port of erts/emulator/beam/io.c (deliver_term_check_port), OTP-29.1.1.
pub(crate) fn port_by_id(id: Term) -> Option<crate::drv::PortRef> {
    crate::port::port_tab_lookup_raw(id, |port| port.is_valid().then(|| port.arc())).flatten()
}

// The port side of `erl_port.h` and `io.c`: lookups on `erts_port`.

/// Borrow the table's port for the current thread progress interval.
// Port of erts/emulator/beam/erl_port.h (erts_port_lookup_raw), OTP-29.1.1.
pub(crate) fn port_tab_lookup_raw<R>(id: Term, f: impl FnOnce(Port) -> R) -> Option<R> {
    port_tab_with_lookup(id, |port| port.map(f))
}

/// Run with the table's port for this thread-progress interval, including a failed lookup.
pub(crate) fn port_tab_with_lookup<R>(id: Term, f: impl FnOnce(Option<Port>) -> R) -> R {
    if !id.is_port() {
        return f(None);
    }
    let _delay = crate::erts_thr_progress_unmanaged_delay();
    f(port_tab_lookup_in_interval(id))
}

pub(crate) fn port_tab_lookup_in_interval(id: Term) -> Option<Port> {
    let slot = erts_port().erts_ptab_pix2intptr(erts_port().erts_ptab_id2pix(id));
    raw::port_slot_by_id(slot, id)
}

/// Borrow a port unless its state matches the caller's invalid-state mask.
// Port of erts/emulator/beam/erl_port.h (erts_port_lookup), OTP-29.1.1.
pub(crate) fn port_tab_lookup_port<R>(
    id: Term,
    invalid_state: u32,
    f: impl FnOnce(Port) -> R,
) -> Option<R> {
    let _delay = crate::erts_thr_progress_unmanaged_delay();
    port_tab_erts_port_lookup(id, invalid_state).map(f)
}

/// Resolve an internal port ID and test its state while the caller delays thread progress.
// Port of erts/emulator/beam/erl_port.h (erts_port_lookup), OTP-29.1.1.
pub(crate) fn port_tab_erts_port_lookup(id: Term, invalid_state: u32) -> Option<Port> {
    if !id.is_port() {
        return None;
    }
    port_tab_lookup_in_interval(id).filter(|port| port.valid_state(invalid_state))
}

/// Borrow and lock the port, then check its state. The caller holds no process locks.
// Port of erts/emulator/beam/erl_port.h (erts_id2port_sflgs, erts_thr_id2port_sflgs), OTP-29.1.1.
pub(crate) fn port_tab_id2port_sflgs<R>(
    id: Term,
    invalid_state: u32,
    f: impl FnOnce(Port) -> R,
) -> Option<R> {
    port_tab_lookup_with_unmanaged_refc(id, |handle| {
        let run = || handle.valid_state(invalid_state).then(|| f(handle));
        handle.serialized(run)
    })
    .flatten()
}

/// Lookup for port operations that end an unmanaged thread's delay before running.
// Port of erts/emulator/beam/erl_port.h (erts_thr_id2port_sflgs, erts_thr_port_lookup) and
// erl_port_task.c (erts_port_task_schedule), OTP-29.1.1.
pub(crate) fn port_tab_lookup_with_unmanaged_refc<R>(
    id: Term,
    f: impl FnOnce(Port) -> R,
) -> Option<R> {
    if !id.is_port() {
        return None;
    }
    let delay = crate::erts_thr_progress_unmanaged_delay();
    let handle = port_tab_lookup_in_interval(id)?;
    if delay.is_managed() {
        return Some(f(handle));
    }
    let retained = handle.arc();
    delay.continue_();
    Some(f(*retained))
}

/// Whether port `id` is live.
pub(crate) fn port_tab_contains(id: Term) -> bool {
    port_tab_lookup_port(id, crate::drv::SFLGS_INVALID_LOOKUP, |_| ()).is_some()
}

/// Live ports in table order (`erts_ptab_processes` scan order).
pub(crate) fn port_tab_for_each(mut f: impl FnMut(Port)) {
    let _delay = crate::erts_thr_progress_unmanaged_delay();
    for slot in erts_port().r.o.tab() {
        if let Some(port) = raw::erts_pix2port(slot) {
            f(port);
        }
    }
}

/// `internal_port_index(id)`: the port table index of a local port id.
// Port of erts/emulator/beam/erl_node_container_utils.h (internal_port_index) and erl_ptab.h
// (erts_ptab_id2pix), OTP-29.1.1.
pub(crate) fn internal_port_index(id: Term) -> u32 {
    debug_assert!(id.is_port());
    erts_port().erts_ptab_id2pix(id)
}

/// `internal_port_data(id)`: the identifier data of a local port id, as the free id ring and
/// `#Port<0.N>` hold it.
// Port of erts/emulator/beam/erl_node_container_utils.h:202 (internal_port_data) and
// erl_ptab.h (erts_ptab_id2data), OTP-29.1.1.
pub(crate) fn internal_port_data(id: Term) -> u64 {
    debug_assert!(id.is_port());
    erts_port().erts_ptab_id2data(id)
}

fn release_port_name(handle: Port) {
    if let Some(name) = handle.registered_atom() {
        crate::register::erts_unregister_name(None, Some(handle), Some(name));
    }
}

impl Port {
    pub(crate) fn owner_pid(&self) -> Pid {
        Pid::from_data(self.connected())
    }
    pub(crate) fn scheduler(&self) -> &'static Scheduler {
        crate::erl_process::erts_scheduler()
    }
    pub(crate) fn port_name(&self) -> String {
        String::from_utf8_lossy(self.command_name()).into_owned()
    }

    /// `(DistEntry *) erts_prtsd_get(prt, ERTS_PRTSD_DIST_ENTRY)`: the distribution entry this
    /// port is the controller of, read without a count.
    pub(crate) fn dist_entry(&self) -> Option<&crate::node_tables::DistEntry> {
        crate::node_tables::raw::port_dist_entry(self)
    }

    /// `(Uint32)(UWord) erts_prtsd_get(prt, ERTS_PRTSD_CONN_ID)`.
    pub(crate) fn dist_conn_id(&self) -> u32 {
        self.erts_prtsd_get(crate::drv::ERTS_PRTSD_CONN_ID).addr() as u32
    }

    /// `!ERTS_PORT_SFLGS_INVALID_LOOKUP`, distinct from occupying a ptab slot.
    pub(crate) fn is_alive(&self) -> bool {
        self.valid_state(crate::drv::SFLGS_INVALID_LOOKUP)
    }
}

pub(crate) fn atom_dyn(s: &str) -> Term {
    Term::atom(global_atoms().intern(s).expect("built-in atom"))
}
pub(crate) fn list(t: Term) -> Option<Vec<Term>> {
    arinsal_term::erl_term::proper_list_terms(t)
}
/// Append a binary's significant bytes: the window `[start_bit, start_bit + bit_len)`
/// of its owner, which is not the owner's whole backing data for a sub-binary.
/// A bitstring whose size is not a multiple of 8 is not iodata.
fn append_binary(term: Term, out: &mut Vec<u8>) -> Option<()> {
    let bits = arinsal_term::erl_bits::bitstring_bit_len(term)?;
    if !bits.is_multiple_of(8) {
        return None;
    }
    let start = out.len();
    out.resize(start + bits / 8, 0);
    arinsal_term::erl_bits::copy_binary_range(term, 0, &mut out[start..]).ok()
}
/// A name in the runtime's native file name encoding: an atom (`allow_atom`), a (deep) list of
/// code points or `[]` (`allow_empty`) through `erts_native_filename_need`/`put`; a binary's bytes
/// as they are.
// Port of erts/emulator/beam/erl_unicode.c (erts_convert_filename_to_native,
// erts_convert_filename_to_encoding), OTP-29.1.1.
pub(crate) fn filename_bytes(t: Term, allow_empty: bool, allow_atom: bool) -> Option<Vec<u8>> {
    if let Some(atom) = t.as_atom() {
        return if allow_atom {
            crate::natives::erl_unicode::native_atom_bytes(atom)
        } else {
            None
        };
    }
    if t.classify() == TermKind::Bitstring {
        let mut out = Vec::new();
        append_binary(t, &mut out)?;
        return Some(out);
    }
    if t == Term::NIL && !allow_empty {
        return None;
    }
    crate::natives::erl_unicode::native_filename_bytes(t)
}
/// The control payload in an inline buffer (`erts_port_control` converts into a temp buffer
/// first, so the common small payload allocates nothing).
// Port of erts/emulator/beam/io.c:4268 (erts_port_control), OTP-29.1.1.
fn control_input(t: Term) -> Option<smallvec::SmallVec<[u8; 256]>> {
    use arinsal_drv::erl_io_queue::{IolistToBuf, erts_iolist_size, erts_iolist_to_buf};
    let mut stack = [0u8; 256];
    match erts_iolist_to_buf(t, &mut stack) {
        IolistToBuf::Ok(len) => Some(smallvec::SmallVec::from_slice(&stack[..len])),
        IolistToBuf::TypeError => None,
        IolistToBuf::Overflow => {
            let size = erts_iolist_size(t)?;
            let mut out = vec![0u8; size];
            match erts_iolist_to_buf(t, &mut out) {
                IolistToBuf::Ok(len) => {
                    out.truncate(len);
                    Some(smallvec::SmallVec::from_vec(out))
                }
                IolistToBuf::Overflow | IolistToBuf::TypeError => None,
            }
        }
    }
}

pub(crate) fn tuple(t: Term) -> Option<Vec<Term>> {
    arinsal_term::erl_term::tuple_terms(t)
}
// Port of erts/emulator/beam/big.c:3505 (term_to_Uint), OTP-29.1.1.
pub(crate) fn unsigned_term(term: Term) -> Option<u64> {
    arinsal_arith::big::term_to_uint(term)
}

fn trace_port_send(trace_scope: Port, receiver: Pid, message: Term, exists: bool) {
    // Port of erts/emulator/beam/erl_trace.c:2221 (trace_port_send), OTP-29.1.1.
    if let Some(receiver) = receiver.to_term() {
        crate::trace::emit_port_event_scoped(
            &trace_scope,
            crate::trace::SEND,
            if exists {
                arinsal_term::atoms::SEND
            } else {
                arinsal_term::atoms::SEND_TO_NON_EXISTING_PROCESS
            },
            &[message, receiver],
        );
    }
}

/// `open_port`'s `*err_typep`: argument parsing failed, `*err_nump` is `BADARG` or
/// `SYSTEM_LIMIT`.
pub(crate) const ERR_TYPE_ARGS: i32 = -3;
/// `*err_typep`: `*err_nump` is an errno.
pub(crate) const ERR_TYPE_ERRNO: i32 = -2;
/// `*err_typep`: the driver's start failed without an error number.
pub(crate) const ERR_TYPE_GENERAL: i32 = -1;
/// `BADARG` of error.h as an `*err_nump`.
pub(crate) const BADARG: i32 = arinsal_term::exc::EXC_BADARG as i32;
/// `SYSTEM_LIMIT` of error.h as an `*err_nump`.
pub(crate) const SYSTEM_LIMIT: i32 = arinsal_term::exc::EXC_SYSTEM_LIMIT as i32;

/// `ERL_DRV_FLAG_USE_INIT_ACK`.
pub(crate) const ERL_DRV_FLAG_USE_INIT_ACK: i32 = 1 << 3;

/// `pipe()` with no close-on-exec, as `spawn_start` creates `ifd`/`ofd`.
// Port of erts/emulator/sys/unix/sys_drivers.c (`spawn_start`), OTP-29.1.1.
pub(crate) fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    raw::pipe()
}

/// `socket()` then `SET_CLOEXEC`.
// Port of erts/emulator/drivers/common/inet_drv.c (`sock_open`) and
// erts/emulator/sys/unix/erl_child_setup.c (`SET_CLOEXEC`), OTP-29.1.1.
pub(crate) fn socket_cloexec(domain: i32, kind: i32, protocol: i32) -> std::io::Result<OwnedFd> {
    raw::socket_cloexec(domain, kind, protocol)
}

/// `accept()` then `SET_CLOEXEC`.
// Port of erts/emulator/drivers/common/inet_drv.c (`sock_accept`) and
// erts/emulator/sys/unix/erl_child_setup.c (`SET_CLOEXEC`), OTP-29.1.1.
pub(crate) fn accept_cloexec(
    fd: impl rustix::fd::AsFd,
    address: &mut [u8],
) -> std::io::Result<OwnedFd> {
    raw::accept_cloexec(fd, address)
}

/// `socketpair()` with no close-on-exec, as `forker_start` creates the UDS.
// Port of erts/emulator/sys/unix/sys_drivers.c (`forker_start`), OTP-29.1.1.
pub(crate) fn socketpair(
    domain: i32,
    kind: i32,
    protocol: i32,
) -> std::io::Result<(OwnedFd, OwnedFd)> {
    raw::socketpair(domain, kind, protocol)
}

/// `fork` + child `dup2` onto fd 3 + `setsid` + `execv`, as `forker_start`.
// Port of erts/emulator/sys/unix/sys_drivers.c (`forker_start`), OTP-29.1.1.
pub(crate) fn forker_fork_exec(executable: &CStr, helper_fd: RawFd, max_files: &CStr) {
    raw::forker_fork_exec(executable, helper_fd, max_files)
}

/// `isatty(0) && isatty(1)` of forker_start.
pub(crate) fn stdio_is_tty() -> bool {
    raw::stdio_is_tty()
}

/// Write stdin's termios to the forker UDS, as forker_start does.
pub(crate) fn write_tty_mode(fd: RawFd) -> std::io::Result<()> {
    raw::write_tty_mode(fd)
}

pub(crate) fn duplicate_fd(fd: RawFd) -> std::io::Result<OwnedFd> {
    raw::duplicate_fd_cloexec(fd)
}

/// `ERTS_CREATE_PORT_FLAG_PARALLELISM`.
pub(crate) const ERTS_CREATE_PORT_FLAG_PARALLELISM: i32 = 1 << 0;

/// Port of erts/emulator/beam/io.c:1203 (erts_schedule_proc2port_signal, the caller side of a
/// reply reference), OTP-29.1.1: called before the port signal is scheduled, so the reply cannot
/// be queued before the save pointer moves. The receive that waits for the reply then starts at
/// the end of the message queue.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:2397 (erts_msgq_set_save_end), OTP-29.1.1.
pub(crate) fn set_save_end(p: &mut crate::CP<'_>) {
    // Port of erts_proc_sig_fetch(c_p): fetching only links queued messages.
    crate::proc_create::raw::fetch_signals(p);
    p.msgq_set_save_end();
}

/// `erts_suspend(c_p, ERTS_PROC_LOCK_MAIN, busy_port)`: under `c_p`'s STATUS lock, store
/// `c_p` on `prt->suspended` and suspend it when stored. `false` when the port stopped being
/// busy, and the operation is to be retried at once.
// Port of erts/emulator/beam/erl_process.c:9369 (erts_suspend), OTP-29.1.1.
fn suspend_on_busy(p: &mut crate::CP<'_>, handle: Port, drv: &crate::drv::Port) -> bool {
    let probe = p.proc_ptr();
    let suspended = probe.erts_suspend_on_busy_port(|| {
        drv.save_suspend_process(|| crate::erts_proclist_create(&probe.erts_proc_inc_refc()))
    });
    if suspended {
        let pid = p.process().self_pid().expect("c_p has a pid");
        crate::natives::erts_debug::notify_busy_port(pid, handle.id());
    }
    suspended
}

/// Resolve a port identifier or its registered name as `erts_whereis_name_to_id` does.
fn port_id(process: &Process, term: Term) -> Option<Term> {
    if term.is_port() {
        return Some(term);
    }
    let name = term.as_atom()?;
    crate::register::whereis_port(Some(process), name)
}

/// `prt->common.id` when `sig_lookup_port` found the port; `None` when it did not.
pub(crate) fn resolved_port_term(process: &Process, term: Term) -> Option<Term> {
    port_id(process, term)
}

pub(crate) fn is_live(id: Term) -> bool {
    crate::port::port_tab_contains(id)
}

/// The synchronous or asynchronous lookup mask for `do_send`.
// Port of erts/emulator/beam/bif.c (do_send), OTP-29.1.1.
pub(crate) fn send_invalid_state() -> u32 {
    if ERTS_PORT_SYNCHRONOUS_OPS.load(Ordering::Relaxed) {
        crate::drv::SFLGS_DEAD
    } else {
        crate::drv::SFLGS_INVALID_LOOKUP
    }
}

/// `prt->data` (erl_port.h): an immediate term is stored as its own word, while a zero-tag word
/// is the pointer to the heap block of a non-immediate term (`ErtsPortDataHeap`). Zero marks a
/// port whose data was cleared during termination.
pub(crate) const PORT_DATA_UNDEFINED: u64 =
    Term::atom(arinsal_term::atoms::UNDEFINED).tagged_word();

/// The word `port_set_data_2` stores for an immediate `data`.
fn port_data_word(term: Term) -> Option<u64> {
    term.is_immed().then(|| term.tagged_word())
}

/// The term of `port_set_data/2` in a heap block of its own (`ErtsPortDataHeap`: the term and
/// the heap fragment it was copied into, with the off-heap list).
// Port of erts/emulator/beam/erl_port.h (ErtsPortDataHeap), OTP-29.1.1.
#[repr(C)]
struct PortDataBlock {
    /// `ErtsPortDataHeap.later_op`: the cleanup node lives in the block being freed.
    later_op: crate::ErtsThrPrgrLaterOp,
    /// The number of trailing words holding the copied term, as `ErtsPortDataHeap::hsize`.
    hsize: usize,
    term: Term,
    /// Off-heap links for objects in the trailing words; the words follow this header inline.
    _owners: arinsal_term::message::InlineHeapOwners,
}

// `offsetof(ErtsPortDataHeap, heap)` in erl_bif_port.c:610-616 is 64 bytes on 64-bit
// (later_op: 32, hsize: 8, data: 8, off_heap: 16).
const _: () = assert!(std::mem::size_of::<PortDataBlock>() == 64);

// Port of erts/emulator/beam/erl_bif_port.c:734 (port_get_data_1), OTP-29.1.1.
pub(crate) fn port_get_data(p: &mut crate::CP<'_>, port: Term) -> Term {
    let Some(id) = port_id(p.process(), port) else {
        p.heap_mut().abi.exc.freason = arinsal_term::exc::EXC_BADARG;
        return Term::NON_VALUE;
    };
    let heap = p.heap_mut();
    let value = crate::port::port_tab_lookup_port(id, crate::drv::SFLGS_INVALID_LOOKUP, |handle| {
        let mut heap = arinsal_term::ProcessHeapHandle(heap);
        handle.f_data().copy_term(&mut heap).ok()
    })
    .flatten();
    value.unwrap_or_else(|| {
        p.heap_mut().abi.exc.freason = arinsal_term::exc::EXC_BADARG;
        Term::NON_VALUE
    })
}

// Port of erts/emulator/beam/erl_bif_port.c:687 (port_set_data_2), OTP-29.1.1.
pub(crate) fn port_set_data(p: &mut crate::CP<'_>, port: Term, data: Term) -> Term {
    let Some(id) = port_id(p.process(), port) else {
        p.heap_mut().abi.exc.freason = arinsal_term::exc::EXC_BADARG;
        return Term::NON_VALUE;
    };
    let value = crate::port::port_tab_lookup_port(id, crate::drv::SFLGS_INVALID_LOOKUP, |handle| {
        let new_data = if let Some(word) = port_data_word(data) {
            word
        } else {
            let size = arinsal_term::size_object(data);
            raw::new_data_word(data, size).ok()?
        };
        let old_data = handle.f_data().swap(new_data);
        if old_data == 0 {
            raw::retire_data(handle.f_data().swap(0));
            return None;
        }
        raw::retire_data(old_data);
        Some(Term::atom(arinsal_term::atoms::TRUE))
    })
    .flatten();
    value.unwrap_or_else(|| {
        p.heap_mut().abi.exc.freason = arinsal_term::exc::EXC_BADARG;
        Term::NON_VALUE
    })
}

// Port of erts/emulator/beam/erl_bif_port.c:322 (erts_internal_port_control_3), OTP-29.1.1.
// Non-inet ports still return the atom `badarg`. `tcp_inet` returns a byte list.
pub(crate) fn port_control(p: &mut crate::CP<'_>, port: Term, op: Term, data: Term) -> Term {
    let caller = p.process().self_pid().expect("a port caller has a pid");
    let Some(id) = port_id(p.process(), port) else {
        return Term::atom(arinsal_term::atoms::BADARG);
    };
    crate::port::port_tab_lookup_raw(id, |handle| driver_control(p, caller, &handle, op, data))
        .unwrap_or_else(|| Term::atom(arinsal_term::atoms::BADARG))
}

// Port of erts/emulator/beam/erl_bif_port.c:263 (erts_internal_port_call_3), OTP-29.1.1.
pub(crate) fn port_call(p: &mut crate::CP<'_>, port: Term, op: Term, data: Term) -> Term {
    let Some(id) = port_id(p.process(), port) else {
        return Term::atom(arinsal_term::atoms::BADARG);
    };
    let result = crate::port::port_tab_lookup_raw(id, |handle| {
        let op = op.as_small().and_then(|n| u32::try_from(n).ok())?;
        let drv = handle;
        Some(drv_sig::call(p, handle, drv, op, data))
    })
    .flatten();
    result.unwrap_or_else(|| Term::atom(arinsal_term::atoms::BADARG))
}

pub(crate) const ERL_DRV_FLAG_SOFT_BUSY: i32 = 1 << 1;

// Port of erts/emulator/beam/erl_bif_port.c:322 (erts_internal_port_control_3) and
// io.c:4268 (erts_port_control) for a loaded driver.
fn driver_control(
    p: &mut crate::CP<'_>,
    caller: Pid,
    drv_port: &crate::drv::Port,
    op: Term,
    data: Term,
) -> Term {
    let Some(opcode) = op.as_small().and_then(|n| u32::try_from(n).ok()) else {
        return Term::atom(arinsal_term::atoms::BADARG);
    };
    // Port of erts/emulator/beam/io.c:4268 (erts_port_control): the iolist is flattened into one
    // buffer sized by erts_iolist_size.
    let Some(bytes) = control_input(data) else {
        return Term::atom(arinsal_term::atoms::BADARG);
    };
    drv_sig::control(p, caller, *drv_port, opcode, bytes)
}

/// `ERTS_PORT_OP_BUSY` without `nosuspend`, after `erts_suspend(BIF_P, ERTS_PROC_LOCK_MAIN,
/// prt)`: `ERTS_BIF_YIELD3(BIF_TRAP_EXPORT(BIF_erts_internal_port_command_3), ...)`. The
/// suspended process redoes the command through its own export once the port is not busy.
// Port of erts/emulator/beam/erl_bif_port.c (erts_internal_port_command_3: ERTS_PORT_OP_BUSY)
// and bif.h (ERTS_BIF_YIELD3), OTP-29.1.1.
#[cold]
#[inline(never)]
fn port_command_yield(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    crate::natives::bif::erts_bif_yield_ret(
        p,
        crate::bif_table::BIF_ERTS_INTERNAL_PORT_COMMAND_3,
        args,
    )
}

pub(crate) fn port_command(p: &mut crate::CP<'_>, port: Term, data: Term, args: &[Term]) -> Term {
    // Port of erts/emulator/beam/erl_bif_port.c:168 (erts_internal_port_command_3), OTP-29.1.1.
    let mut nosuspend = false;
    let mut force = false;
    if args.len() == 3 {
        // `BIF_RET(am_badopt)` before lookup: no HANDLE_SIGNALS tail.
        let Some(options) = list(args[2]) else {
            return Term::atom(arinsal_term::atoms::BADOPT);
        };
        for option in options {
            if option == Term::atom(arinsal_term::atoms::NOSUSPEND) {
                nosuspend = true;
            } else if option == Term::atom(arinsal_term::atoms::FORCE) {
                force = true;
            } else {
                return Term::atom(arinsal_term::atoms::BADOPT);
            }
        }
    }
    let prt = resolved_port_term(p.process(), port);
    let Some(id) = port_id(p.process(), port) else {
        return crate::natives::erl_bif_port::after_port_return(
            p,
            port,
            prt,
            Term::atom(arinsal_term::atoms::BADARG),
            crate::natives::erl_bif_port::PortExiting::Error,
        );
    };
    crate::port::port_tab_with_lookup(id, |handle| {
        let Some(handle) = handle else {
            return crate::natives::erl_bif_port::after_port_return(
                p,
                port,
                prt,
                Term::atom(arinsal_term::atoms::BADARG),
                crate::natives::erl_bif_port::PortExiting::Error,
            );
        };
        if force {
            // tcp_inet sets ERL_DRV_FLAG_SOFT_BUSY (inet_drv.c driver flags).
            // spawn/fd drivers do not, so `force` is `notsup` there.
            let soft_busy = handle.driver().flags() & ERL_DRV_FLAG_SOFT_BUSY != 0;
            if !soft_busy {
                return crate::natives::erl_bif_port::after_port_return(
                    p,
                    port,
                    prt,
                    Term::atom(arinsal_term::atoms::NOTSUP),
                    crate::natives::erl_bif_port::PortExiting::Error,
                );
            }
        }
        let retval = {
            // Port of erts/emulator/beam/erl_bif_port.c:168 (erts_internal_port_command_3).
            let flags = drv_sig::OutputFlags {
                bang: false,
                nosuspend,
                force,
            };
            loop {
                let pid = p.process().self_pid().expect("a port caller has a pid");
                match drv_sig::output(p, pid, handle, handle, pid, data, flags, true) {
                    drv_sig::PortOp::Done => break Term::atom(arinsal_term::atoms::TRUE),
                    drv_sig::PortOp::Dropped | drv_sig::PortOp::Badarg => {
                        break Term::atom(arinsal_term::atoms::BADARG);
                    }
                    drv_sig::PortOp::Busy if nosuspend => {
                        break Term::atom(arinsal_term::atoms::FALSE);
                    }
                    drv_sig::PortOp::Busy => {
                        if suspend_on_busy(p, handle, &handle) {
                            return port_command_yield(p, args);
                        }
                    }
                    drv_sig::PortOp::BusyScheduled(reference)
                    | drv_sig::PortOp::Scheduled(reference) => {
                        break match reference {
                            Some(reference) => drv_sig::reference_term(p, reference),
                            None => Term::atom(arinsal_term::atoms::TRUE),
                        };
                    }
                }
            }
        };
        crate::natives::erl_bif_port::after_port_return(
            p,
            port,
            prt,
            retval,
            crate::natives::erl_bif_port::PortExiting::Error,
        )
    })
}

// Port of erts/emulator/beam/erl_bif_port.c:233 (erts_internal_port_close_1), OTP-29.1.1.
pub(crate) fn port_close(p: &mut crate::CP<'_>, caller: Pid, port: Term) -> Term {
    let result = port_id(p.process(), port).and_then(|id| {
        crate::port::port_tab_lookup_raw(id, |handle| {
            let drv = handle;
            // The `{Caller, close}` receive trace is emitted when the exit signal executes
            // (drv_sig::exit, io.c:2196 call_deliver_port_exit).
            let normal = Term::atom(arinsal_term::atoms::NORMAL);
            match drv_sig::exit(p, caller, handle, drv, false, caller, normal, true) {
                PortOp::Scheduled(Some(reference)) => drv_sig::reference_term(p, reference),
                PortOp::Done => Term::atom(arinsal_term::atoms::TRUE),
                // erl_bif_port.c:405: a dropped close answers `badarg`.
                PortOp::Dropped | PortOp::Badarg => Term::atom(arinsal_term::atoms::BADARG),
                _ => {
                    unreachable!("port exit cannot be busy or schedule without a reference")
                }
            }
        })
    });
    result.unwrap_or_else(|| Term::atom(arinsal_term::atoms::BADARG))
}

/// Apply an exit signal to a port and deliver its reason to linked processes.
pub(crate) fn exit_port(p: &mut crate::CP<'_>, port: Term, reason: Term) -> bool {
    if !port.is_port() {
        return false;
    }
    // `kill` reaches links as `killed` in erts_deliver_port_exit (io.c:3854).
    let _delay = crate::erts_thr_progress_unmanaged_delay();
    crate::port::port_tab_erts_port_lookup(port, send_invalid_state())
        .map(|handle| {
            let Some(caller) = p.process().self_pid() else {
                return false;
            };
            // An exit signal to a port that is gone is dropped (bif.c:1794).
            let _ = drv_sig::exit(p, caller, handle, handle, false, caller, reason, false);
            true
        })
        .unwrap_or(true)
}

pub(crate) fn connect(p: &mut crate::CP<'_>, port: Term, pid: Term) -> Term {
    let badarg = Term::atom(arinsal_term::atoms::BADARG);
    let Some(id) = port_id(p.process(), port) else {
        return badarg;
    };
    let from = p.process().self_pid().expect("a port caller has a pid");
    let to = Pid::from_term(pid);
    crate::port::port_tab_lookup_raw(id, |handle| {
        let drv = handle;
        match drv_sig::connect(p, handle, drv, false, from, to, true) {
            PortOp::Done => Term::atom(arinsal_term::atoms::TRUE),
            PortOp::Scheduled(Some(reference)) => drv_sig::reference_term(p, reference),
            _ => badarg,
        }
    })
    .unwrap_or(badarg)
}

/// Add a process to a port's link set.
///
/// Port of erts/emulator/beam/bif.c (link_1 for a port): the calling process updates
/// its own link tree first, then the port gets the signal.
pub(crate) fn link(p: &mut crate::CP<'_>, id: Term, pid: Pid) -> bool {
    crate::port::port_tab_lookup_raw(id, |handle| drv_sig::link(p, handle, pid)).unwrap_or(false)
}

/// Start a process-originated port unlink and keep its id in the process link.
// Port of erts/emulator/beam/bif.c (unlink_1, internal port), OTP-29.1.1.
pub(crate) fn unlink(p: &mut crate::CP<'_>, port: Term, pid: Pid) -> Option<Term> {
    crate::port::port_tab_with_lookup(port, |handle| {
        let (links, heap, psd) = p.links_rootset_mut();
        let mut link = links.get_mut(port)?;
        if link.view().unlinking() != 0 {
            return None;
        }
        if link.view().is_priority() {
            link.set_priority(false);
            Process::prio_item_deleted(
                &mut heap.abi.sig_qs,
                psd,
                crate::receive::PrioItemType::Link,
            );
        }
        let Some(handle) = handle.filter(|handle| handle.live()) else {
            links.remove(port);
            return None;
        };
        let id = crate::process::erts_proc_sig_new_unlink_id(Some(&mut heap.abi.uniq));
        let operation = UnlinkOp::new(pid.into(), id);
        link.set_unlinking(id);
        drv_sig::unlink(p, handle, handle, operation)
    })
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_unlink_ack)
// and io.c (port_unlink_failure), OTP-29.1.1.
fn send_unlink_ack(port: Term, operation: UnlinkOp) {
    let (to, _) = operation.fields();
    let ack = operation.into_ack_signal::<MonitorInfo, OriginMonitor, crate::Event>(port);
    crate::process::erts_proc_sig_send_unlink_ack(None, port, Pid::from_internal(to), ack);
}

/// Return the operation to the originating port, if its driver port still exists.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_UNLINK) and
// io.c (erts_port_unlink_ack), OTP-29.1.1.
pub(crate) fn unlink_ack(p: &mut crate::CP<'_>, pid: Pid, mut operation: UnlinkOp) {
    let (port, _) = operation.fields();
    crate::port::port_tab_lookup_raw(port, |handle| {
        if !handle.live() {
            return;
        }
        operation.set_from(pid.into());
        drv_sig::unlink_ack(p, handle, handle, operation);
    });
}

/// Demonitor one port. The caller already removed the origin from its monitor tree.
///
/// Port of erts/emulator/beam/bif.c:504-510 and io.c:2850 (`erts_port_demonitor`),
/// OTP-29.1.1.
pub(crate) fn demonitor_port(
    p: &mut crate::CP<'_>,
    port_id: Term,
    origin: crate::proc_create::ProcessMonitor,
) {
    crate::port::port_tab_lookup_port(port_id, crate::drv::SFLGS_DEAD, |handle| {
        drv_sig::demonitor(p, handle, handle, origin);
    });
}

/// Port of erts/emulator/beam/erl_nif.c:1097 (enif_port_command): `erts_port_output_async`
/// of `data` on behalf of `from`; `false` when the port is gone.
pub(crate) fn nif_port_command(port: Term, from: Pid, data: Term) -> bool {
    crate::port::port_tab_lookup_with_unmanaged_refc(port, |handle| {
        if !handle.valid_state(send_invalid_state()) {
            return false;
        }
        if drv_sig::output_async(from, handle, data).is_some() {
            return true;
        }
        crate::utils::erts_send_error_to_logger_nogl(&format!(
            "Bad value on output port '{}'\n",
            handle.port_name()
        ));
        false
    })
    .unwrap_or(false)
}

/// Suspend `process` on the busy port if it is still busy.
// Port of erts/emulator/beam/erl_process.c (erts_suspend), OTP-29.1.1.
pub(crate) fn erts_suspend_on_port(p: &mut crate::CP<'_>, handle: Port) {
    suspend_on_busy(p, handle, &handle);
}

/// Send a bang command to the port already looked up by `do_send`.
// Port of erts/emulator/beam/io.c (erts_port_command), OTP-29.1.1.
pub(crate) fn erts_port_command(
    p: &mut crate::CP<'_>,
    handle: Port,
    message: Term,
    nosuspend: bool,
) -> PortOp {
    use arinsal_term::{atoms, raw::Tuple2};

    let drv = handle;
    let want_ref = ERTS_PORT_SYNCHRONOUS_OPS.load(Ordering::Relaxed);
    if let Ok(outer) = Tuple2::try_from(message) {
        let (from, command) = outer.pair();
        if let Some(from) = Pid::from_term(from) {
            let sender = p.process().self_pid().expect("a port caller has a pid");
            if command == Term::atom(atoms::CLOSE) {
                return drv_sig::exit(
                    p,
                    sender,
                    handle,
                    drv,
                    true,
                    from,
                    Term::atom(atoms::NORMAL),
                    want_ref,
                );
            }
            if let Ok(inner) = Tuple2::try_from(command) {
                let (op, argument) = inner.pair();
                if op == Term::atom(atoms::COMMAND) {
                    let flags = drv_sig::OutputFlags {
                        bang: true,
                        nosuspend,
                        force: false,
                    };
                    return drv_sig::output(
                        p, sender, handle, drv, from, argument, flags, want_ref,
                    );
                }
                if op == Term::atom(atoms::CONNECT) {
                    let to = Pid::from_term(argument);
                    return drv_sig::connect(p, handle, drv, true, from, to, want_ref);
                }
            }
        }
    }
    drv_sig::bad_port_signal(p, handle, drv, true, false, want_ref)
}

pub(crate) fn port_info(p: &mut crate::CP<'_>, port: Term, item: Option<Term>) -> Term {
    let id = match (port.is_port(), port.as_atom()) {
        (true, _) => port,
        (false, Some(name)) => {
            let Some(id) = port_id(p.process(), Term::atom(name)) else {
                return Term::atom(arinsal_term::atoms::UNDEFINED);
            };
            id
        }
        (false, None) => return Term::atom(arinsal_term::atoms::BADARG),
    };
    crate::port::port_tab_lookup_raw(id, |handle| drv_sig::info(p, handle, item))
        .unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED))
}

// Port of erts/emulator/beam/erl_bif_info.c:3661 (erts_bld_port_info), OTP-29.1.1.
fn bld_port_info<H: HeapAlloc + ?Sized>(
    mut heap: Option<&mut H>,
    words: &mut usize,
    handle: Port,
    key: &str,
    registered_name: Option<arinsal_term::Atom>,
) -> Option<Term> {
    use arinsal_term::atoms;

    let drv = handle;
    let value = match key {
        "id" => Term::make_small(i64::from(internal_port_index(handle.id()))),
        "links" => handle.links().with(handle, |links| {
            let links = links
                .iter()
                .filter(|link| link.unlinking() == 0)
                .map(|link| link.other());
            bld_port_info_list(heap.as_deref_mut(), words, links, false)
        })?,
        "monitors" => handle.monitors().with(handle, |monitors| {
            bld_port_info_list(
                heap.as_deref_mut(),
                words,
                monitors.iter().map(|mon| mon.other()),
                true,
            )
        })?,
        "monitored_by" => handle.lt_monitors().with(handle, |monitors| {
            bld_port_info_list(
                heap.as_deref_mut(),
                words,
                monitors.iter().map(|mon| mon.other()),
                false,
            )
        })?,
        "name" => {
            if let Some(heap) = heap.as_deref_mut() {
                TermBuilder::new(heap).bytes_to_list(drv.command_name())
            } else {
                *words += 2 * drv.command_name().len();
                Term::NIL
            }
        }
        "connected" => handle.owner_pid().into(),
        "input" => bld_port_info_uint(heap.as_deref_mut(), words, drv.bytes_in()),
        "output" => bld_port_info_uint(heap.as_deref_mut(), words, drv.bytes_out()),
        "os_pid" => match drv.os_pid() {
            pid if pid >= 0 => bld_port_info_uint(heap.as_deref_mut(), words, pid as u64),
            _ => Term::atom(atoms::UNDEFINED),
        },
        "registered_name" => match registered_name {
            Some(name) => Term::atom(name),
            None => return Some(Term::NIL),
        },
        "memory" => {
            // link_size and monitor_size assign the size of the last element visited.
            const LINK_SIZE: u64 = 48;
            const MONITOR_HALF_SIZE: u64 = 72;
            let mut memory = if handle
                .lt_monitors()
                .with(handle, |monitors| monitors.iter().next().is_some())
                || handle
                    .monitors()
                    .with(handle, |monitors| monitors.iter().next().is_some())
            {
                MONITOR_HALF_SIZE
            } else if handle
                .links()
                .with(handle, |links| links.iter().next().is_some())
            {
                LINK_SIZE
            } else {
                0
            };
            memory += handle.f_data().data_size();
            memory += handle.linebuf_memory();
            bld_port_info_uint(heap.as_deref_mut(), words, memory)
        }
        "queue_size" => bld_port_info_uint(heap.as_deref_mut(), words, drv.queue_size() as u64),
        // Port of erts/emulator/beam/erl_bif_info.c (erts_port_info, locking), OTP-29.1.1.
        "locking" => crate::atom_cache::put(
            if drv.port_state() & crate::drv::SFLG_PORT_SPECIFIC_LOCK != 0 {
                debug_assert!(
                    drv.driver().flags() & crate::drv::ERL_DRV_FLAG_USE_PORT_LOCKING != 0
                );
                "port_level"
            } else {
                debug_assert!(
                    drv.driver().flags() & crate::drv::ERL_DRV_FLAG_USE_PORT_LOCKING == 0
                );
                "driver_level"
            },
        ),
        "parallelism" => Term::atom(
            if drv.sched_flags() & crate::drv::port_task::PTS_FLG_PARALLELISM != 0 {
                atoms::TRUE
            } else {
                atoms::FALSE
            },
        ),
        _ => return None,
    };
    if let Some(heap) = heap {
        Some(TermBuilder::new(heap).tuple2(crate::atom_cache::put(key), value))
    } else {
        *words += 3;
        Some(Term::NIL)
    }
}

// Port of erts/emulator/beam/erl_bif_info.c:3676-3743 (collect and cons port links/monitors), OTP-29.1.1.
fn bld_port_info_list<H: HeapAlloc + ?Sized>(
    heap: Option<&mut H>,
    words: &mut usize,
    entries: impl Iterator<Item = Term>,
    origin_monitor: bool,
) -> Option<Term> {
    let mut list = Term::NIL;
    if let Some(heap) = heap {
        for entry in entries {
            let entry = if origin_monitor {
                TermBuilder::new(heap).tuple2(Term::atom(arinsal_term::atoms::PROCESS), entry)
            } else {
                let size = arinsal_term::size_object(entry);
                arinsal_term::copy_struct(entry, heap, size)
            };
            list = TermBuilder::new(heap).cons(entry, list);
        }
    } else {
        for entry in entries {
            *words += 2 + if origin_monitor {
                3
            } else {
                arinsal_term::size_object(entry)
            };
        }
    }
    Some(list)
}

// Port of erts/emulator/beam/utils.c (erts_bld_uint), OTP-29.1.1.
fn bld_port_info_uint<H: HeapAlloc + ?Sized>(
    heap: Option<&mut H>,
    words: &mut usize,
    value: u64,
) -> Term {
    if let Some(heap) = heap {
        TermBuilder::new(heap).int_from_u64(value)
    } else {
        if value > arinsal_term::MAX_SMALL as u64 {
            *words += 2;
        }
        Term::NIL
    }
}

/// Sizes of the `Port` fields, for the layout test in `inet_drv`.
#[cfg(test)]
pub(crate) fn layout_sizes() -> Vec<String> {
    use std::mem::size_of;
    vec![
        format!("LinkTree={}", size_of::<crate::proc_create::LinkTree>()),
        format!(
            "MonitorTree={}",
            size_of::<crate::proc_create::MonitorTree>()
        ),
        format!(
            "MonitorList={}",
            size_of::<crate::proc_create::TargetMonitorList>()
        ),
    ]
}

#[cfg(test)]
mod term_helper_tests {
    use super::{list, tuple, unsigned_term};
    use arinsal_term::{Term, TermBuilder, VecHeap};

    #[test]
    fn unsigned_term_matches_term_to_uint() {
        let mut heap = VecHeap::new();
        assert_eq!(unsigned_term(Term::small(0).unwrap()), Some(0));
        assert_eq!(unsigned_term(Term::small(42).unwrap()), Some(42));
        assert_eq!(unsigned_term(Term::small(-1).unwrap()), None);

        let big_u64 = arinsal_arith::big::from_u64(1_u64 << 60, &mut heap).unwrap();
        assert_eq!(unsigned_term(big_u64), Some(1_u64 << 60));

        let big_max = arinsal_arith::big::from_u64(u64::MAX - 1, &mut heap).unwrap();
        assert_eq!(unsigned_term(big_max), Some(u64::MAX - 1));

        let neg_big = arinsal_arith::big::copy_sign(big_u64, true, &mut heap).unwrap();
        assert_eq!(unsigned_term(neg_big), None);

        let too_big = TermBuilder::new(&mut heap)
            .bignum_times(big_u64, big_u64)
            .unwrap();
        assert_eq!(unsigned_term(too_big), None);

        assert_eq!(unsigned_term(Term::atom(arinsal_term::atoms::TRUE)), None);
    }

    #[test]
    fn tuple_and_list_decode_live_terms_safely() {
        let mut heap = VecHeap::new();
        let a = Term::small(1).unwrap();
        let b = Term::small(2).unwrap();
        let t = TermBuilder::new(&mut heap).tuple2(a, b);
        assert_eq!(tuple(t), Some(vec![a, b]));
        assert_eq!(tuple(a), None);

        let tail = TermBuilder::new(&mut heap).cons(b, Term::NIL);
        let l = TermBuilder::new(&mut heap).cons(a, tail);
        assert_eq!(list(l), Some(vec![a, b]));
        let improper = TermBuilder::new(&mut heap).cons(a, b);
        assert_eq!(list(improper), None);
    }
}
