//! Raw accesses for the erts `ESockDescriptor` layout.
//!
//! Mutexes are `ErlNifMutex*` (heap-allocated). The fields they protect sit next to them in
//! the descriptor, as in prim_socket_int.h. Every `unsafe` for that layout lives here.

use super::esock_descriptor::{
    ESockDescriptor, ESockMeta, ESockMonitor, ESockRequestQueue, ESockRequestQueueElement,
    ESockRequestor, ESockSendfileCounters, ErlNifBinary, ErlNifMonitor, ErlNifPid, INVALID_SOCKET,
    Socket,
};
use super::{ReqView, Requestor};
use arinsal_nif::ErlNifEnv;
use arinsal_term::MagicBin;
use arinsal_term::Term;
use socket2::{SockAddr, SockRef};
use std::cell::UnsafeCell;
use std::ffi::{c_int, c_void};
use std::mem::size_of;
use std::os::fd::BorrowedFd;
use std::ptr;

// SAFETY: `readMtx`/`writeMtx` serialize every field access of an `ESockDescriptor` the same
// way erts `ErlNifMutex` does.
unsafe impl Send for ESockDescriptor {}
// SAFETY: same mutex split as the `Send` impl: threads only touch fields they locked.
unsafe impl Sync for ESockDescriptor {}

/// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_alloc_descriptor), OTP-29.1.1.
pub(super) fn alloc_descriptor(
    kind: *mut c_void,
    initialize: impl FnOnce() -> ESockDescriptor,
) -> MagicBin {
    let data = arinsal_nif::enif_alloc_resource(kind, size_of::<ESockDescriptor>());
    assert!(
        !data.is_null(),
        "socket resource type is installed by on_load"
    );
    // SAFETY: `enif_alloc_resource` returned the aligned, unpublished descriptor storage
    // and the allocation's count. Transfer that count after initializing the descriptor.
    unsafe {
        data.cast::<ESockDescriptor>().write(initialize());
        arinsal_nif::adopt_allocated_resource(data)
    }
}

pub(super) fn descriptor(owner: &MagicBin) -> Option<&ESockDescriptor> {
    let data = super::resource_data(owner)?;
    // SAFETY: the registered socket type identifies the initialized descriptor and the
    // shared borrow of the counted owner keeps that data live.
    Some(unsafe { &*data.cast::<ESockDescriptor>() })
}

/// `ESOCK_GET_RESOURCE(env, term, &descP)`: `enif_get_resource` with the `sockets` type.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (ESOCK_GET_RESOURCE), OTP-29.1.1.
pub(super) fn get_resource<'a>(env: *mut ErlNifEnv, term: Term) -> Option<&'a ESockDescriptor> {
    let kind = super::nifs::SOCKET_RESOURCE_TYPE.load(std::sync::atomic::Ordering::Acquire);
    let mut data = ptr::null_mut();
    if arinsal_nif::enif_get_resource(env, term, kind, &mut data) == 0 {
        return None;
    }
    // SAFETY: the `sockets` type identifies an initialized descriptor, and `term`, an
    // argument of the running NIF call, holds a count on the resource for the call.
    Some(unsafe { &*data.cast::<ESockDescriptor>() })
}

fn with_callback_socket(data: *mut c_void, visit: impl FnOnce(&super::Sock)) {
    // SAFETY: the resource API holds a count around a registered stop or down callback.
    // `Sock` is transparent over the counted `MagicBin` borrowed for that call.
    unsafe {
        arinsal_nif::with_callback_resource(data, |owner| {
            visit(&*ptr::from_ref(owner).cast::<super::Sock>());
        });
    }
}

pub(crate) use arinsal_nif::ErlNifMutex;

/// `MCREATE(N)` = `enif_mutex_create(N)`.
// Port of erts/emulator/nifs/common/socket_int.h (MCREATE), OTP-29.1.1.
pub(crate) fn mcreate(name: &std::ffi::CStr) -> *mut ErlNifMutex {
    arinsal_nif::enif_mutex_create(name.as_ptr().cast_mut())
}

/// `MLOCK(M)` = `enif_mutex_lock(M)`.
pub(crate) fn mlock(mtx: *mut ErlNifMutex) {
    arinsal_nif::enif_mutex_lock(mtx);
}

/// `MUNLOCK(M)` = `enif_mutex_unlock(M)`.
pub(crate) fn munlock(mtx: *mut ErlNifMutex) {
    arinsal_nif::enif_mutex_unlock(mtx);
}

/// `sysconf(_SC_IOV_MAX)`, `data.iov_max`.
pub(crate) fn sysconf_iov_max() -> i32 {
    // SAFETY: `sysconf` reads a configuration value and has no memory preconditions.
    unsafe { libc::sysconf(libc::_SC_IOV_MAX) as i32 }
}

unsafe extern "C" {
    fn setprotoent(stayopen: c_int);
    fn getprotoent() -> *mut libc::protoent;
    fn endprotoent();
}

/// `setprotoent(TRUE)`, the `getprotoent()` loop and `endprotoent()` of
/// `esock_supports_protocols`; the caller holds `data.protocolsMtx`, which serializes the
/// libc protocol database cursor. `visit` gets the name, the aliases and the number.
pub(crate) fn each_protoent(mut visit: impl FnMut(&[u8], &[&[u8]], c_int)) {
    // SAFETY: `data.protocolsMtx` is held, so no other thread moves the database cursor;
    // each entry `getprotoent` returns stays valid until the next call, and `p_aliases` is a
    // null-terminated array of C strings. Darwin's libinfo packs that array without pointer
    // alignment, so its entries are read unaligned.
    unsafe {
        setprotoent(1);
        loop {
            let pe = getprotoent();
            if pe.is_null() {
                break;
            }
            let mut aliases = Vec::new();
            let mut alias = (*pe).p_aliases;
            loop {
                let name = alias.read_unaligned();
                if name.is_null() {
                    break;
                }
                aliases.push(std::ffi::CStr::from_ptr(name).to_bytes());
                alias = alias.add(1);
            }
            let name = std::ffi::CStr::from_ptr((*pe).p_name).to_bytes();
            visit(name, &aliases, (*pe).p_proto);
        }
        endprotoent();
    }
}

/// `MDESTROY` of both descriptor mutexes, `esock_dtor`.
pub(crate) fn destroy_mutexes(desc: &mut ESockDescriptor) {
    for mtx in [&mut desc.write_mtx, &mut desc.read_mtx] {
        if !mtx.is_null() {
            arinsal_nif::enif_mutex_destroy(*mtx);
            *mtx = ptr::null_mut();
        }
    }
}

// Every field erts mutates in place under `readMtx`/`writeMtx` is an `UnsafeCell` in
// `ESockDescriptor`. `view` and `update` are the only accesses to those cells: the reference
// they form lives for the closure only, and the closures never reach the same field again.

/// A shared view of a descriptor field the caller has locked.
fn view<T, R>(field: &UnsafeCell<T>, f: impl FnOnce(&T) -> R) -> R {
    // SAFETY: the caller holds the erts mutex (`readMtx`/`writeMtx`) covering this field, so no
    // thread writes it while the shared reference lives.
    f(unsafe { &*field.get() })
}

/// An in-place update of a descriptor field the caller has locked exclusively.
fn update<T, R>(field: &UnsafeCell<T>, f: impl FnOnce(&mut T) -> R) -> R {
    // SAFETY: the caller holds the erts mutex covering this field exclusively (both mutexes for
    // `closerPid`/`ctrlPid`/`sock`), so this is the only reference to it while `f` runs.
    f(unsafe { &mut *field.get() })
}

pub(crate) fn read_u32(field: &UnsafeCell<u32>) -> u32 {
    view(field, |v| *v)
}
pub(crate) fn write_u32(field: &UnsafeCell<u32>, value: u32) {
    update(field, |v| *v = value);
}
pub(crate) fn read_i32(field: &UnsafeCell<i32>) -> i32 {
    view(field, |v| *v)
}
pub(crate) fn write_i32(field: &UnsafeCell<i32>, value: i32) {
    update(field, |v| *v = value);
}
pub(crate) fn read_u64(field: &UnsafeCell<u64>) -> u64 {
    view(field, |v| *v)
}
pub(crate) fn write_u64(field: &UnsafeCell<u64>, value: u64) {
    update(field, |v| *v = value);
}
pub(crate) fn add_u64(field: &UnsafeCell<u64>, n: u64) {
    update(field, |v| *v += n);
}
pub(crate) fn read_usize(field: &UnsafeCell<usize>) -> usize {
    view(field, |v| *v)
}
pub(crate) fn write_usize(field: &UnsafeCell<usize>, value: usize) {
    update(field, |v| *v = value);
}

pub(crate) fn monitor_init() -> ESockMonitor {
    ESockMonitor {
        mon: ErlNifMonitor {
            data: [0; size_of::<*mut c_void>() * 4],
        },
        is_active: 0,
    }
}

/// `esock_requestor_init`.
pub(crate) fn requestor_init() -> ESockRequestor {
    ESockRequestor {
        pid: pid_undefined(),
        mon: monitor_init(),
        env: ptr::null_mut(),
        r#ref: atom_undefined(),
        sock: INVALID_SOCKET,
        data_p: ptr::null_mut(),
    }
}

/// `enif_set_pid_undefined`.
pub(crate) fn pid_undefined() -> ErlNifPid {
    let mut pid = Term::NIL;
    arinsal_nif::enif_set_pid_undefined(&mut pid);
    ErlNifPid { pid }
}

/// `esock_atom_undefined`.
pub(crate) fn atom_undefined() -> Term {
    super::atom(super::A::undefined)
}

pub(crate) fn store_pid(slot: &UnsafeCell<ErlNifPid>, pid: Option<&ErlNifPid>) {
    update(slot, |slot| {
        *slot = pid.copied().unwrap_or_else(pid_undefined)
    });
}

pub(crate) fn load_pid(slot: &UnsafeCell<ErlNifPid>) -> Option<ErlNifPid> {
    let pid = view(slot, |slot| *slot);
    (arinsal_nif::enif_is_pid_undefined(&pid.pid) == 0).then_some(pid)
}

pub(crate) fn read_env(field: &UnsafeCell<*mut ErlNifEnv>) -> *mut ErlNifEnv {
    view(field, |v| *v)
}
pub(crate) fn write_env(field: &UnsafeCell<*mut ErlNifEnv>, value: *mut ErlNifEnv) {
    update(field, |v| *v = value);
}
pub(crate) fn read_term(field: &UnsafeCell<Term>) -> Term {
    view(field, |v| *v)
}
pub(crate) fn write_term(field: &UnsafeCell<Term>, value: Term) {
    update(field, |v| *v = value);
}

pub(crate) fn store_monitor(slot: &UnsafeCell<ESockMonitor>, mon: Option<u64>) {
    update(slot, |slot| set_monitor(slot, mon));
}

pub(crate) fn load_monitor(slot: &UnsafeCell<ESockMonitor>) -> Option<u64> {
    view(slot, get_monitor)
}

fn set_monitor(slot: &mut ESockMonitor, mon: Option<u64>) {
    let id = mon.unwrap_or(0).to_ne_bytes();
    // `ErlNifMonitor` is 32 bytes of opaque storage; the first 8 hold the handle.
    slot.mon.data[..id.len()].copy_from_slice(&id);
    slot.is_active = i32::from(mon.is_some());
}

fn get_monitor(slot: &ESockMonitor) -> Option<u64> {
    if slot.is_active == 0 {
        return None;
    }
    let mut id = [0u8; 8];
    id.copy_from_slice(&slot.mon.data[..8]);
    let id = u64::from_ne_bytes(id);
    (id != 0).then_some(id)
}

/// `setopt(otp, meta)`: `enif_clear_env(descP->meta.env)`, then
/// `descP->meta.ref = CP_TERM(descP->meta.env, eVal)`; covered by `writeMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_otp_meta), OTP-29.1.1.
pub(crate) fn store_meta(meta: &UnsafeCell<ESockMeta>, value: Term) {
    update(meta, |meta| {
        arinsal_nif::enif_clear_env(meta.env);
        meta.r#ref = arinsal_nif::enif_make_copy(meta.env, value);
    });
}

/// `CP_TERM(env, descP->meta.ref)`; covered by `writeMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_otp_meta), OTP-29.1.1.
pub(crate) fn load_meta(meta: &UnsafeCell<ESockMeta>, env: *mut ErlNifEnv) -> Term {
    view(meta, |meta| arinsal_nif::enif_make_copy(env, meta.r#ref))
}

/// `enif_clear_env(descP->meta.env); descP->meta.ref = esock_atom_undefined`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_close_socket), OTP-29.1.1.
pub(crate) fn clear_meta(meta: &UnsafeCell<ESockMeta>) {
    update(meta, |meta| {
        arinsal_nif::enif_clear_env(meta.env);
        meta.r#ref = atom_undefined();
    });
}

/// `esock_free_env`.
pub(crate) fn esock_free_env(env: *mut ErlNifEnv) {
    if !env.is_null() {
        arinsal_nif::enif_free_env(env);
    }
}

/// Move `req` into `dst`: the slot takes over the env.
fn store_requestor(dst: &mut ESockRequestor, req: Requestor, sock: Socket) {
    esock_free_env(dst.env);
    let req = std::mem::ManuallyDrop::new(req);
    dst.pid = req.pid;
    set_monitor(&mut dst.mon, req.mon);
    dst.env = req.env;
    dst.r#ref = req.r#ref;
    dst.sock = sock;
    dst.data_p = ptr::null_mut();
}

fn view_requestor(src: &ESockRequestor) -> ReqView {
    ReqView {
        pid: src.pid,
        mon: get_monitor(&src.mon),
        r#ref: src.r#ref,
    }
}

/// Move the requestor out of `src` and reset the slot (`esock_requestor_init`).
fn take_requestor(src: &mut ESockRequestor) -> Requestor {
    let req = Requestor {
        pid: src.pid,
        mon: get_monitor(&src.mon),
        env: src.env,
        r#ref: src.r#ref,
    };
    *src = requestor_init();
    req
}

/// `esock_requestor_release` without the demonitor, which the callers do.
fn release_requestor(dst: &mut ESockRequestor) {
    if !dst.env.is_null() {
        arinsal_nif::enif_clear_env(dst.env);
    }
    esock_free_env(dst.env);
    *dst = requestor_init();
}

pub(crate) fn view_current(
    requestor: &UnsafeCell<ESockRequestor>,
    pointer: &UnsafeCell<*mut ESockRequestor>,
) -> Option<ReqView> {
    if view(pointer, |p| p.is_null()) {
        return None;
    }
    Some(view(requestor, view_requestor))
}

pub(crate) fn take_current(
    requestor: &UnsafeCell<ESockRequestor>,
    pointer: &UnsafeCell<*mut ESockRequestor>,
) -> Option<Requestor> {
    if view(pointer, |p| p.is_null()) {
        return None;
    }
    update(pointer, |p| *p = ptr::null_mut());
    Some(update(requestor, take_requestor))
}

pub(crate) fn store_current(
    requestor: &UnsafeCell<ESockRequestor>,
    pointer: &UnsafeCell<*mut ESockRequestor>,
    value: Option<Requestor>,
    sock: Socket,
) {
    // erts `currentWriterP = &currentWriter` (or NULL) beside the requestor it points at.
    let target = match value {
        Some(req) => {
            update(requestor, |slot| store_requestor(slot, req, sock));
            requestor.get()
        }
        None => {
            update(requestor, release_requestor);
            ptr::null_mut()
        }
    };
    update(pointer, |p| *p = target);
}

/// `enif_clear_env(reqP->env); reqP->ref = CP_TERM(reqP->env, ref)`.
pub(crate) fn set_requestor_ref(requestor: &UnsafeCell<ESockRequestor>, reference: Term) {
    update(requestor, |slot| {
        if slot.env.is_null() {
            slot.env = arinsal_nif::enif_alloc_env();
        } else {
            arinsal_nif::enif_clear_env(slot.env);
        }
        slot.r#ref = arinsal_nif::enif_make_copy(slot.env, reference);
    });
}

pub(crate) fn set_requestor_mon(requestor: &UnsafeCell<ESockRequestor>, mon: Option<u64>) {
    update(requestor, |slot| set_monitor(&mut slot.mon, mon));
}

pub(crate) fn queue_len(queue: *mut ESockRequestQueue) -> usize {
    // SAFETY: the caller holds the mutex covering this queue.
    unsafe {
        let mut n = 0;
        let mut cur = (*queue).first;
        while !cur.is_null() {
            n += 1;
            cur = (*cur).next_p;
        }
        n
    }
}

/// `qsearch4pid`.
pub(crate) fn queue_search(queue: *mut ESockRequestQueue, pid: &ErlNifPid) -> bool {
    // SAFETY: the caller holds the mutex covering this queue.
    unsafe {
        let mut cur = (*queue).first;
        while !cur.is_null() {
            if (*cur).data.pid == *pid {
                return true;
            }
            cur = (*cur).next_p;
        }
        false
    }
}

/// `qpush`.
pub(crate) fn queue_push(queue: *mut ESockRequestQueue, req: Requestor, sock: Socket) {
    let mut element = Box::new(ESockRequestQueueElement {
        next_p: ptr::null_mut(),
        data: requestor_init(),
    });
    store_requestor(&mut element.data, req, sock);
    let raw = Box::into_raw(element);
    // SAFETY: the caller holds the mutex covering this queue; `raw` is a unique element.
    unsafe {
        if (*queue).last.is_null() {
            (*queue).first = raw;
        } else {
            (*(*queue).last).next_p = raw;
        }
        (*queue).last = raw;
    }
}

/// `qpop`.
pub(crate) fn queue_pop(queue: *mut ESockRequestQueue) -> Option<Requestor> {
    // SAFETY: the caller holds the mutex covering this queue.
    unsafe {
        let first = (*queue).first;
        if first.is_null() {
            return None;
        }
        (*queue).first = (*first).next_p;
        if (*queue).first.is_null() {
            (*queue).last = ptr::null_mut();
        }
        let mut element = Box::from_raw(first);
        Some(take_requestor(&mut element.data))
    }
}

/// `qunqueue`: the first element of `pid` (with `reference`, when given) is removed.
pub(crate) fn queue_unqueue(
    queue: *mut ESockRequestQueue,
    pid: &ErlNifPid,
    reference: Option<Term>,
) -> Option<Requestor> {
    // SAFETY: the caller holds the mutex covering this queue.
    unsafe {
        let mut prev: *mut ESockRequestQueueElement = ptr::null_mut();
        let mut cur = (*queue).first;
        while !cur.is_null() {
            let data = &(*cur).data;
            let matched = data.pid == *pid
                && reference.is_none_or(|r| arinsal_nif::enif_compare(data.r#ref, r) == 0);
            if matched {
                let next = (*cur).next_p;
                if prev.is_null() {
                    (*queue).first = next;
                } else {
                    (*prev).next_p = next;
                }
                if (*queue).last == cur {
                    (*queue).last = prev;
                }
                let mut element = Box::from_raw(cur);
                return Some(take_requestor(&mut element.data));
            }
            prev = cur;
            cur = (*cur).next_p;
        }
        None
    }
}

pub(crate) fn free_queue(queue: *mut ESockRequestQueue) {
    while queue_pop(queue).is_some() {}
}

/// `recv_alloc_buf` on `descP->buf`; the caller holds `readMtx`.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (recv_alloc_buf), OTP-29.1.1.
pub(crate) fn recv_alloc_buf(buf: &UnsafeCell<ErlNifBinary>, size: usize) -> bool {
    update(buf, |buf| {
        if buf.data.is_null() {
            arinsal_nif::enif_alloc_binary(size, buf) != 0
        } else if size != buf.size {
            arinsal_nif::enif_realloc_binary(buf, size) != 0
        } else {
            true
        }
    })
}

/// `descP->buf` data and size; the caller holds `readMtx`.
pub(crate) fn recv_buf_ptr(buf: &UnsafeCell<ErlNifBinary>) -> (*mut u8, usize) {
    view(buf, |buf| (buf.data, buf.size))
}

/// `recv_create_bin` from `descP->buf`; the caller holds `readMtx`.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (recv_create_bin), OTP-29.1.1.
pub(crate) fn recv_create_bin(buf: &UnsafeCell<ErlNifBinary>, size: usize) -> Option<ErlNifBinary> {
    update(buf, |buf| recv_create_bin_from(buf, size))
}

/// `recv_create_bin(bufP, size, &bin)`: hand the buffer over as the result (shrunk when
/// the shrink is small), or copy into a new binary and keep the buffer.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (recv_create_bin), OTP-29.1.1.
pub(crate) fn recv_create_bin_from(buf: &mut ErlNifBinary, size: usize) -> Option<ErlNifBinary> {
    let mut bin = ErlNifBinary::default();
    if size >= buf.size {
        std::mem::swap(&mut bin, buf);
        buf.size = bin.size;
        Some(bin)
    } else if size >= (buf.size & !4095) || size >= (buf.size >> 1) + (buf.size >> 2) {
        std::mem::swap(&mut bin, buf);
        buf.size = bin.size;
        (arinsal_nif::enif_realloc_binary(&mut bin, size) != 0).then_some(bin)
    } else {
        if arinsal_nif::enif_alloc_binary(size, &mut bin) == 0 {
            return None;
        }
        // SAFETY: both binaries hold at least `size` bytes and are distinct allocations.
        unsafe { ptr::copy_nonoverlapping(buf.data, bin.data, size) };
        Some(bin)
    }
}

fn free_buf(buf: &mut ErlNifBinary) {
    if !buf.data.is_null() {
        arinsal_nif::enif_release_binary(buf);
        buf.data = ptr::null_mut();
    }
}

/// The writable bytes of a binary allocated by `enif_alloc_binary`, at its `data` also when
/// the size is 0 (`val.data` as a kernel buffer).
pub(crate) fn binary_bytes_mut(bin: &mut ErlNifBinary) -> &mut [u8] {
    if bin.data.is_null() {
        return &mut [];
    }
    // SAFETY: `enif_alloc_binary` filled `bin` with `bin.size` writable bytes at `bin.data`,
    // owned by this binary until it is released or made a term.
    unsafe { std::slice::from_raw_parts_mut(bin.data, bin.size) }
}

/// The bytes of an inspected or allocated `ErlNifBinary`.
pub(crate) fn binary_bytes(bin: &ErlNifBinary) -> &[u8] {
    if bin.data.is_null() {
        return &[];
    }
    // SAFETY: `enif_inspect_binary` / `enif_alloc_binary` set `size` readable bytes at
    // `data`, alive while the term (or the binary) is.
    unsafe { std::slice::from_raw_parts(bin.data, bin.size) }
}

/// A `SockAddr` copied into an `ESockAddress` (`sockaddr_storage`).
pub(crate) fn sockaddr_storage_of(addr: &SockAddr) -> libc::sockaddr_storage {
    let mut storage = zeroed_storage();
    // SAFETY: `addr.len()` bytes fit `sockaddr_storage`.
    unsafe {
        ptr::copy_nonoverlapping(
            addr.as_ptr().cast::<u8>(),
            (&mut storage as *mut libc::sockaddr_storage).cast::<u8>(),
            addr.len() as usize,
        );
        storage
    }
}

/// The bytes of a `sockaddr_storage` (`ESockAddress`).
pub(crate) fn storage_bytes(storage: &libc::sockaddr_storage) -> &[u8] {
    // SAFETY: plain-old-data viewed as its own size in bytes.
    unsafe {
        std::slice::from_raw_parts(
            (storage as *const libc::sockaddr_storage).cast::<u8>(),
            size_of::<libc::sockaddr_storage>(),
        )
    }
}

/// `sock_close`: the errno of `close(2)`, or 0.
pub(crate) fn close_socket(fd: i32) -> i32 {
    if fd < 0 {
        return 0;
    }
    // SAFETY: `fd` is a uniquely owned descriptor taken from `descP->sock` or `sendfileHandle`.
    if unsafe { libc::close(fd) } < 0 {
        std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO)
    } else {
        0
    }
}

pub(crate) fn close_fd(fd: i32) {
    let _ = close_socket(fd);
}

/// Run `f` with a borrowed fd of a live socket without taking ownership.
pub(crate) fn with_fd<R>(fd: i32, f: impl FnOnce(BorrowedFd<'_>) -> R) -> R {
    // SAFETY: `fd` is a live socket owned by the descriptor for the duration of `f`.
    f(unsafe { BorrowedFd::borrow_raw(fd) })
}

/// Run `f` with a `SockRef` of `fd` without taking ownership.
pub(crate) fn with_sock<R>(fd: i32, f: impl FnOnce(SockRef<'_>) -> R) -> R {
    with_fd(fd, |borrowed| f(SockRef::from(&borrowed)))
}

/// `descP->sendfileCountersP`, allocated on first use; covered by `writeMtx`.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (essio_sendfile_start), OTP-29.1.1.
#[allow(clippy::mut_from_ref)]
pub(crate) fn sendfile_counters(
    slot: &UnsafeCell<*mut ESockSendfileCounters>,
) -> &mut ESockSendfileCounters {
    update(slot, |p| {
        if p.is_null() {
            *p = Box::into_raw(Box::default());
        }
    });
    // SAFETY: the block is allocated above and owned by the descriptor until dealloc; the
    // caller holds `writeMtx`, the only lock covering it.
    unsafe { &mut *view(slot, |p| *p) }
}

/// A copy of `*descP->sendfileCountersP`, `None` while it is NULL.
pub(crate) fn sendfile_counters_view(
    slot: &UnsafeCell<*mut ESockSendfileCounters>,
) -> Option<ESockSendfileCounters> {
    let p = view(slot, |p| *p);
    // SAFETY: a non-null pointer is the live block allocated by `sendfile_counters`.
    (!p.is_null()).then(|| unsafe { *p })
}

/// `sendfile(2)` for `essio_sendfile`: `(res, bytes_sent, error)`.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (essio_sendfile), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(crate) fn sock_sendfile(
    sock: i32,
    file: i32,
    offset: &mut i64,
    chunk: usize,
) -> (isize, usize, i32) {
    let prev = *offset;
    let mut off = *offset as libc::off_t;
    // SAFETY: both fds are owned by the descriptor during the call; `off` is writable.
    let res = unsafe { libc::sendfile(sock, file, &mut off, chunk) };
    let error = if res < 0 { sock_errno() } else { 0 };
    *offset = off as i64;
    (res, (*offset - prev) as usize, error)
}
/// `sendfile(2)` for `essio_sendfile`: `(res, bytes_sent, error)`.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (essio_sendfile, __DARWIN__),
// OTP-29.1.1.
#[cfg(target_os = "macos")]
pub(crate) fn sock_sendfile(
    sock: i32,
    file: i32,
    offset: &mut i64,
    chunk: usize,
) -> (isize, usize, i32) {
    let mut sbytes = chunk as libc::off_t;
    // SAFETY: both fds are owned by the descriptor during the call; `sbytes` is writable.
    let res = unsafe {
        libc::sendfile(
            file,
            sock,
            *offset as libc::off_t,
            &mut sbytes,
            ptr::null_mut(),
            0,
        )
    } as isize;
    let error = if res < 0 { sock_errno() } else { 0 };
    if res < 0 && error != libc::EAGAIN && error != libc::EINTR {
        sbytes = 0;
    } else {
        *offset += sbytes as i64;
    }
    (res, sbytes as usize, error)
}

fn sock_errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EINVAL)
}

/// `essio_dtor` resource cleanup of pointer fields after requestors are demonitored.
pub(crate) fn free_descriptor_storage(desc: &mut ESockDescriptor) {
    free_buf(desc.buf.get_mut());
    release_requestor(desc.current_reader.get_mut());
    *desc.current_reader_p.get_mut() = ptr::null_mut();
    release_requestor(desc.current_writer.get_mut());
    *desc.current_writer_p.get_mut() = ptr::null_mut();
    release_requestor(desc.current_acceptor.get_mut());
    *desc.current_acceptor_p.get_mut() = ptr::null_mut();
    release_requestor(desc.connector.get_mut());
    *desc.connector_p.get_mut() = ptr::null_mut();
    free_queue(desc.readers_q.get());
    free_queue(desc.writers_q.get());
    free_queue(desc.acceptors_q.get());
    let counters = desc.sendfile_counters_p.get_mut();
    if !counters.is_null() {
        // SAFETY: unique sendfile counter block allocated by `sendfile_counters`.
        drop(unsafe { Box::from_raw(*counters) });
        *counters = ptr::null_mut();
    }
    let sendfile = desc.sendfile_handle.get_mut();
    if *sendfile != INVALID_SOCKET {
        close_fd(*sendfile);
        *sendfile = INVALID_SOCKET;
    }
    esock_free_env(std::mem::replace(desc.close_env.get_mut(), ptr::null_mut()));
    // `esock_dealloc_descriptor`: `esock_free_env(descP->meta.env)`.
    esock_free_env(std::mem::replace(
        &mut desc.meta.get_mut().env,
        ptr::null_mut(),
    ));
}

/// `argv[0..argc]` of a NIF call.
pub(crate) fn args<'a>(argc: c_int, argv: *const Term) -> &'a [Term] {
    let Ok(len) = usize::try_from(argc) else {
        return &[];
    };
    if argv.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: the emulator passes `argc` live argument registers at `argv` for the call.
    unsafe { std::slice::from_raw_parts(argv, len) }
}

/// A new binary of `env` holding `bytes`.
pub(crate) fn make_binary(env: *mut ErlNifEnv, bytes: &[u8]) -> Option<Term> {
    let mut term = Term::NIL;
    let data = arinsal_nif::enif_make_new_binary(env, bytes.len(), &mut term);
    if data.is_null() {
        return None;
    }
    // SAFETY: enif_make_new_binary returned `bytes.len()` writable bytes at `data`.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len()) };
    Some(term)
}

/// `*priv_data = value` in a load callback.
pub(crate) fn put_priv(priv_data: *mut *mut c_void, value: *mut c_void) {
    if !priv_data.is_null() {
        // SAFETY: the emulator passes a writable `void **priv_data` to the callback.
        unsafe { priv_data.write(value) }
    }
}

/// `esock_dtor`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c:18445 (esock_dtor), OTP-29.1.1.
pub(crate) extern "C" fn esock_dtor(_env: *mut ErlNifEnv, obj: *mut c_void) {
    if obj.is_null() {
        return;
    }
    // SAFETY: a `sockets` resource holds the `ESockDescriptor` written at alloc.
    unsafe { obj.cast::<ESockDescriptor>().drop_in_place() }
}

/// `esock_stop`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c:18487 (esock_stop), OTP-29.1.1.
pub(crate) extern "C" fn esock_stop(
    env: *mut ErlNifEnv,
    obj: *mut c_void,
    _fd: c_int,
    direct: c_int,
) {
    if direct == 0 {
        with_callback_socket(obj, |socket| super::lifecycle::stop_callback(env, socket));
    }
}

/// Port of erts/emulator/nifs/common/socket_util.c:1394 (esock_decode_sockaddr_un), OTP-29.1.1.
pub(crate) fn decode_sockaddr_un(path: &[u8]) -> Option<SockAddr> {
    let extra = if cfg!(target_os = "linux") && path.first() == Some(&0) {
        0
    } else {
        1
    };
    let sun_path_len = std::mem::size_of::<libc::sockaddr_un>()
        - std::mem::offset_of!(libc::sockaddr_un, sun_path);
    if path.len() + extra > sun_path_len {
        return None;
    }
    // SAFETY: `try_init` zeroes storage; we write a `sockaddr_un` of `sun_path + path.len`
    // bytes the same way erts memcpy's `bin.data` into `sun_path`.
    unsafe {
        SockAddr::try_init(|storage, len| {
            let un = storage.cast::<libc::sockaddr_un>();
            (*un).sun_family = libc::AF_UNIX as libc::sa_family_t;
            ptr::copy_nonoverlapping(
                path.as_ptr().cast::<libc::c_char>(),
                (*un).sun_path.as_mut_ptr(),
                path.len(),
            );
            let addr_len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + path.len();
            *len = addr_len as libc::socklen_t;
            Ok(())
        })
        .ok()
        .map(|(_, addr)| addr)
    }
}

/// Port of erts/emulator/nifs/common/socket_util.c:2774 (esock_decode_sockaddr_native),
/// OTP-29.1.1.
pub(crate) fn decode_sockaddr_native(family: i32, bytes: &[u8]) -> Option<SockAddr> {
    let sa_data_off = std::mem::offset_of!(libc::sockaddr, sa_data);
    let max = std::mem::size_of::<libc::sockaddr_storage>().saturating_sub(sa_data_off);
    if bytes.len() > max {
        return None;
    }
    // SAFETY: `try_init` zeroes storage; we write `sa_family` and `sa_data` as erts memcpy's
    // the native address bytes after the family field.
    unsafe {
        SockAddr::try_init(|storage, len| {
            let sa = storage.cast::<libc::sockaddr>();
            (*sa).sa_family = family as libc::sa_family_t;
            ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                (*sa).sa_data.as_mut_ptr().cast::<u8>(),
                bytes.len(),
            );
            *len = (sa_data_off + bytes.len()) as libc::socklen_t;
            Ok(())
        })
        .ok()
        .map(|(_, addr)| addr)
    }
}

/// `esock_down`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c:18639 (esock_down), OTP-29.1.1.
pub(crate) extern "C" fn esock_down(
    env: *mut ErlNifEnv,
    obj: *mut c_void,
    pid: *mut c_void,
    mon: *mut c_void,
) {
    // SAFETY: the resource API passes a live pid and an initialized monitor to `down`.
    let (pid, id) = unsafe {
        (
            pid.cast::<Term>().read(),
            mon.cast::<u64>().read_unaligned(),
        )
    };
    let pid = super::ErlNifPid { pid };
    with_callback_socket(obj, |socket| {
        super::lifecycle::essio_down(env, socket, &pid, id)
    });
}

// `prim_socket_nif.c` calls these emulator functions through `erl_nif.h`; they are
// defined by the VM executable, as `prim_tty` links `enif_select`.
unsafe extern "C" {
    #[link_name = "enif_select_x"]
    fn c_enif_select_x(
        env: *mut c_void,
        event: c_int,
        flags: c_int,
        obj: *mut c_void,
        pid: *const Term,
        msg: Term,
        msg_env: *mut c_void,
    ) -> c_int;
    #[link_name = "enif_send"]
    fn c_enif_send(env: *mut c_void, pid: *const Term, msg_env: *mut c_void, msg: Term) -> c_int;
    #[link_name = "enif_dynamic_resource_call"]
    fn c_enif_dynamic_resource_call(
        env: *mut c_void,
        module: Term,
        name: Term,
        rsrc: Term,
        call_data: *mut c_void,
    ) -> c_int;
}

/// `enif_dynamic_resource_call(env, prim_file, efile, f_ref, &dc_dup)` for the prim_file
/// dup dyncall; non-zero when `f_ref` is no `prim_file:efile` resource.
pub(crate) fn enif_dynamic_resource_call_dup(
    env: *mut ErlNifEnv,
    module: Term,
    name: Term,
    f_ref: Term,
    dc_dup: &mut arinsal_nif_file::PrimFileNifDyncallDup,
) -> c_int {
    // SAFETY: the VM exports the OTP C ABI symbol; `dc_dup` is a live, exclusive
    // `struct prim_file_nif_dyncall_dup` for the call.
    unsafe {
        c_enif_dynamic_resource_call(
            env.cast(),
            module,
            name,
            f_ref,
            std::ptr::from_mut(dc_dup).cast(),
        )
    }
}

/// `enif_select_x(env, fd, mode, descP, pid, msg, NULL)`; `pid` `None` is `NULL`.
pub(crate) fn enif_select_x(
    env: *mut ErlNifEnv,
    event: c_int,
    flags: c_int,
    obj: *mut c_void,
    pid: Option<&Term>,
    msg: Term,
) -> c_int {
    let pid = pid.map_or(ptr::null(), ptr::from_ref);
    // SAFETY: the VM exports the OTP C ABI symbol; `env` is the caller's environment,
    // `obj` a live socket resource and `pid` NULL or a live local pid.
    unsafe { c_enif_select_x(env.cast(), event, flags, obj, pid, msg, ptr::null_mut()) }
}

/// `enif_send(env, pid, msg_env, msg)`; `msg_env` null means `msg` lives in `env`.
pub(crate) fn enif_send(
    env: *mut ErlNifEnv,
    pid: &Term,
    msg_env: *mut ErlNifEnv,
    msg: Term,
) -> bool {
    // SAFETY: the VM exports the OTP C ABI symbol; `pid` is a pid term and `msg` was built
    // in `msg_env` (or `env` when it is null).
    unsafe { c_enif_send(env.cast(), pid, msg_env.cast(), msg) != 0 }
}

/// `dup(2)`: a new descriptor for `fd`, or -1 with `errno` set.
pub(crate) fn dup(fd: i32) -> i32 {
    // SAFETY: dup only reads the descriptor number; the kernel validates it.
    unsafe { libc::dup(fd) }
}

/// `sock_getopt(sock, level, opt, NULL, NULL)`.
pub(crate) fn getsockopt_no_buffer(fd: i32, level: c_int, opt: c_int) -> c_int {
    // SAFETY: getsockopt accepts NULL optval and optlen; the kernel validates them.
    unsafe { libc::getsockopt(fd, level, opt, ptr::null_mut(), ptr::null_mut()) }
}

/// `sock_setopt(sock, level, opt, &val, sizeof(val))` of a plain C option value.
pub(crate) fn sock_setopt_val<T: Copy>(fd: i32, level: c_int, opt: c_int, val: &T) -> c_int {
    // SAFETY: `val` is a live plain C value of `size_of::<T>()` bytes for the call.
    unsafe {
        libc::setsockopt(
            fd,
            level,
            opt,
            ptr::from_ref(val).cast(),
            size_of::<T>() as libc::socklen_t,
        )
    }
}

/// `sock_getopt(sock, level, opt, &val, &valSz)` with `valSz = sizeof(val)`, for a plain C
/// value (int, `struct linger`, `struct in_addr`) every bit pattern of which is valid.
pub(crate) fn sock_getopt_val<T: Copy>(fd: i32, level: c_int, opt: c_int, val: &mut T) -> c_int {
    let mut len = size_of::<T>() as libc::socklen_t;
    // SAFETY: `val` is writable for `len` bytes and any bytes the kernel writes form a valid
    // `T` (callers only use integer and integer-only structs).
    unsafe { libc::getsockopt(fd, level, opt, ptr::from_mut(val).cast(), &mut len) }
}

/// `sock_setopt(sock, level, opt, val, sizeof(val))`.
pub(crate) fn sock_setopt(fd: i32, level: c_int, opt: c_int, val: &[u8]) -> c_int {
    // SAFETY: `val` is live for the call and its length is the option length.
    unsafe {
        libc::setsockopt(
            fd,
            level,
            opt,
            val.as_ptr().cast(),
            val.len() as libc::socklen_t,
        )
    }
}

/// `sock_getopt(sock, level, opt, val.data, &vsz)`: the returned length, or -1.
pub(crate) fn sock_getopt(fd: i32, level: c_int, opt: c_int, val: &mut [u8]) -> isize {
    let mut len = val.len() as libc::socklen_t;
    // SAFETY: `val` is writable for `len` bytes and `len` starts at its size.
    let res = unsafe { libc::getsockopt(fd, level, opt, val.as_mut_ptr().cast(), &mut len) };
    if res < 0 { -1 } else { len as isize }
}

/// `iovec->iovcnt`, first lowered to `limit` when given (`iovec->iovcnt = iov_max`).
pub(crate) fn iovec_cnt(iov: *mut arinsal_nif::ErlNifIOVec, limit: Option<usize>) -> usize {
    // SAFETY: `iov` is the live `ErlNifIOVec` `enif_inspect_iovec` returned.
    unsafe {
        if let Some(limit) = limit {
            (*iov).iovcnt = limit as c_int;
        }
        (*iov).iovcnt as usize
    }
}

/// An all-zero `ESockAddress` (`sys_memzero`).
pub(crate) fn zeroed_storage() -> libc::sockaddr_storage {
    // SAFETY: `sockaddr_storage` is plain data; all zero bytes is a valid value.
    unsafe { std::mem::zeroed() }
}

/// `iovec->iov[i].iov_len`.
pub(crate) fn iovec_len(iov: *mut arinsal_nif::ErlNifIOVec, i: usize) -> usize {
    // SAFETY: `i < iovcnt` and `iov->iov` holds `iovcnt` entries.
    unsafe { (*(*iov).iov.add(i)).iov_len }
}

/// `sock_sendv`: `writev(sock, iovec->iov, iovec->iovcnt)`.
pub(crate) fn sock_sendv(fd: i32, iov: *mut arinsal_nif::ErlNifIOVec) -> isize {
    // SAFETY: `SysIOVec` is `struct iovec`; `iov` holds `iovcnt` entries over live binaries.
    unsafe { libc::writev(fd, (*iov).iov.cast::<libc::iovec>(), (*iov).iovcnt) }
}

/// `sock_sendmsg` with `msg_name` = `addr`, `msg_iov` = the iovec and `msg_control` = the
/// `decode_cmsghdrs` output: `NULL` without a `ctrl`, else the buffer even when nothing was
/// encoded into it, as essio_sendmsg passes `ctrlBuf` with `ctrlBufUsed` 0. Darwin rejects
/// such a header with EINVAL; Linux ignores a zero `msg_controllen`.
pub(crate) fn sock_sendmsg(
    fd: i32,
    addr: Option<&SockAddr>,
    iov: *mut arinsal_nif::ErlNifIOVec,
    ctrl: Option<&[u8]>,
    flags: c_int,
) -> isize {
    // SAFETY: zeroed msghdr is valid; every pointer set below outlives the call.
    unsafe {
        let mut hdr: libc::msghdr = std::mem::zeroed();
        if let Some(addr) = addr {
            hdr.msg_name = addr.as_ptr().cast_mut().cast();
            hdr.msg_namelen = addr.len();
        }
        hdr.msg_iov = (*iov).iov.cast::<libc::iovec>();
        hdr.msg_iovlen = (*iov).iovcnt as _;
        if let Some(ctrl) = ctrl {
            hdr.msg_control = ctrl.as_ptr().cast_mut().cast();
            hdr.msg_controllen = ctrl.len() as _;
        }
        libc::sendmsg(fd, &hdr, flags)
    }
}

/// One message of `sock_sendmmsg`: the address, the inspected I/O vector and the encoded
/// control messages.
#[cfg(target_os = "linux")]
pub(crate) struct SendMMsg<'a> {
    pub addr: Option<&'a SockAddr>,
    pub iov: *mut arinsal_nif::ErlNifIOVec,
    pub ctrl: &'a [u8],
}

/// `sock_sendmmsg(descP->sock, sendMmsghdrs, msgCount, flags)` over `mmsghdr`s built from
/// `msgs`; the result and each header's `msg_len`.
#[cfg(target_os = "linux")]
pub(crate) fn sock_sendmmsg(fd: i32, msgs: &[SendMMsg<'_>], flags: c_int) -> (c_int, Vec<u32>) {
    // SAFETY: zeroed mmsghdrs are valid; every address, iovec array and control buffer they
    // point to is borrowed from `msgs` and outlives the call.
    unsafe {
        let mut hdrs: Vec<libc::mmsghdr> = msgs
            .iter()
            .map(|msg| {
                let mut hdr: libc::mmsghdr = std::mem::zeroed();
                if let Some(addr) = msg.addr {
                    hdr.msg_hdr.msg_name = addr.as_ptr().cast_mut().cast();
                    hdr.msg_hdr.msg_namelen = addr.len();
                }
                hdr.msg_hdr.msg_iov = (*msg.iov).iov.cast::<libc::iovec>();
                hdr.msg_hdr.msg_iovlen = (*msg.iov).iovcnt as _;
                if !msg.ctrl.is_empty() {
                    hdr.msg_hdr.msg_control = msg.ctrl.as_ptr().cast_mut().cast();
                    hdr.msg_hdr.msg_controllen = msg.ctrl.len() as _;
                }
                hdr
            })
            .collect();
        let result = libc::sendmmsg(fd, hdrs.as_mut_ptr(), hdrs.len() as _, flags as _);
        (result, hdrs.iter().map(|hdr| hdr.msg_len).collect())
    }
}

/// What `recvmmsg` reports for one message: `msg_len`, `msg_namelen`, `msg_flags` and
/// `msg_controllen`.
#[cfg(target_os = "linux")]
pub(crate) struct RecvMMsg {
    pub msg_len: usize,
    pub namelen: libc::socklen_t,
    pub flags: c_int,
    pub controllen: usize,
}

/// `sock_recvmmsg(descP->sock, recvMmsghdrs, vlen, flags, NULL)`: message `i` goes to
/// `bufs[i * buf_sz..]`, `ctrls[i * ctrl_sz..]` and `addrs[i]`.
#[cfg(target_os = "linux")]
pub(crate) fn sock_recvmmsg(
    fd: i32,
    bufs: &mut [u8],
    buf_sz: usize,
    ctrls: &mut [u8],
    ctrl_sz: usize,
    addrs: &mut [libc::sockaddr_storage],
    flags: c_int,
) -> (c_int, Vec<RecvMMsg>) {
    let vlen = addrs.len();
    assert!(bufs.len() >= vlen * buf_sz && ctrls.len() >= vlen * ctrl_sz);
    // SAFETY: zeroed mmsghdrs are valid; message `i` points at disjoint, writable slices of
    // `bufs`, `ctrls` and `addrs` with the lengths set below, all outliving the call.
    unsafe {
        let mut iovecs: Vec<libc::iovec> = (0..vlen)
            .map(|i| libc::iovec {
                iov_base: bufs.as_mut_ptr().add(i * buf_sz).cast(),
                iov_len: buf_sz,
            })
            .collect();
        let mut hdrs: Vec<libc::mmsghdr> = (0..vlen)
            .map(|i| {
                let mut hdr: libc::mmsghdr = std::mem::zeroed();
                hdr.msg_hdr.msg_name = addrs.as_mut_ptr().add(i).cast();
                hdr.msg_hdr.msg_namelen = size_of::<libc::sockaddr_storage>() as _;
                hdr.msg_hdr.msg_iov = iovecs.as_mut_ptr().add(i);
                hdr.msg_hdr.msg_iovlen = 1;
                hdr.msg_hdr.msg_control = ctrls.as_mut_ptr().add(i * ctrl_sz).cast();
                hdr.msg_hdr.msg_controllen = ctrl_sz as _;
                hdr
            })
            .collect();
        let result = libc::recvmmsg(
            fd,
            hdrs.as_mut_ptr(),
            vlen as _,
            flags as _,
            ptr::null_mut(),
        );
        let msgs = hdrs
            .iter()
            .map(|hdr| RecvMMsg {
                msg_len: hdr.msg_len as usize,
                namelen: hdr.msg_hdr.msg_namelen,
                flags: hdr.msg_hdr.msg_flags,
                controllen: hdr.msg_hdr.msg_controllen,
            })
            .collect();
        (result, msgs)
    }
}

unsafe extern "C" {
    #[link_name = "enif_thread_type"]
    fn c_enif_thread_type() -> c_int;
    #[link_name = "enif_schedule_nif"]
    fn c_enif_schedule_nif(
        env: *mut c_void,
        fun_name: *const std::ffi::c_char,
        flags: c_int,
        fp: arinsal_nif::NifFn,
        argc: c_int,
        argv: *const Term,
    ) -> Term;
}

/// `ERL_NIF_THR_NORMAL_SCHEDULER`.
pub(crate) const ERL_NIF_THR_NORMAL_SCHEDULER: c_int = 1;

/// `enif_thread_type()`.
pub(crate) fn enif_thread_type() -> c_int {
    // SAFETY: the VM exports the OTP C ABI symbol; it reads the calling thread's type.
    unsafe { c_enif_thread_type() }
}

/// `enif_schedule_nif(env, name, flags, fp, argc, argv)`.
pub(crate) fn enif_schedule_nif(
    env: *mut ErlNifEnv,
    fun_name: &std::ffi::CStr,
    flags: c_int,
    fp: arinsal_nif::NifFn,
    args: &[Term],
) -> Term {
    // SAFETY: the VM exports the OTP C ABI symbol; `env` is the calling NIF's environment and
    // `args` its live argument array.
    unsafe {
        c_enif_schedule_nif(
            env.cast(),
            fun_name.as_ptr(),
            flags,
            fp,
            args.len() as c_int,
            args.as_ptr(),
        )
    }
}

/// `sock_recv` into `descP->buf`.
pub(crate) fn sock_recv(fd: i32, buf: (*mut u8, usize), flags: c_int) -> isize {
    // SAFETY: `buf` is the live receive binary of `buf.1` bytes; readMtx is held.
    unsafe { libc::recv(fd, buf.0.cast(), buf.1, flags) }
}

/// `sock_recvfrom` into `descP->buf`.
pub(crate) fn sock_recvfrom(
    fd: i32,
    buf: (*mut u8, usize),
    flags: c_int,
    from: &mut libc::sockaddr_storage,
    from_len: &mut libc::socklen_t,
) -> isize {
    // SAFETY: `buf` is the live receive binary; `from`/`from_len` are writable.
    unsafe {
        libc::recvfrom(
            fd,
            buf.0.cast(),
            buf.1,
            flags,
            (from as *mut libc::sockaddr_storage).cast(),
            from_len,
        )
    }
}

/// `sock_recvmsg` into `descP->buf` with a ctrl binary; returns the result, the address
/// length, `msg_flags` and `msg_controllen`.
pub(crate) fn sock_recvmsg(
    fd: i32,
    buf: (*mut u8, usize),
    ctrl: &ErlNifBinary,
    flags: c_int,
    addr: &mut libc::sockaddr_storage,
) -> (isize, libc::socklen_t, c_int, usize) {
    // SAFETY: zeroed msghdr is valid; data, ctrl and address buffers are writable with the
    // lengths set below and outlive the call.
    unsafe {
        let mut iov = libc::iovec {
            iov_base: buf.0.cast(),
            iov_len: buf.1,
        };
        let mut hdr: libc::msghdr = std::mem::zeroed();
        hdr.msg_name = (addr as *mut libc::sockaddr_storage).cast();
        hdr.msg_namelen = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        hdr.msg_iov = &mut iov;
        hdr.msg_iovlen = 1;
        hdr.msg_control = ctrl.data.cast();
        hdr.msg_controllen = ctrl.size as _;
        let result = libc::recvmsg(fd, &mut hdr, flags);
        (
            result,
            hdr.msg_namelen,
            hdr.msg_flags,
            hdr.msg_controllen as usize,
        )
    }
}

/// `sock_connect(descP->sock, (struct sockaddr*) addrP, addrLen)`: 0, or -1 with `errno` set.
pub(crate) fn sock_connect(fd: i32, addr: &libc::sockaddr_storage, len: libc::socklen_t) -> c_int {
    // SAFETY: `addr` is a live `ESockAddress` and `len` does not exceed its size; the kernel
    // validates `fd` and the address.
    unsafe { libc::connect(fd, ptr::from_ref(addr).cast(), len) }
}

/// `ioctl(descP->sock, req, arg)`: 0, or -1 with `errno` set.
pub(crate) fn sock_ioctl(fd: i32, request: u64, arg: *mut c_void) -> c_int {
    // SAFETY: the descriptor is an open socket protected by its read lock, and each caller
    // supplies a live request buffer with the platform `ifreq`/`ifconf`/`int` layout the
    // request expects, until return.
    unsafe { libc::ioctl(fd, request as libc::c_ulong, arg) }
}
