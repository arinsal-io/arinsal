//! Raw accesses for the erts `ESockDescriptor` layout.
//!
//! Mutexes are `ErlNifMutex*` (heap-allocated). The fields they protect sit next to them in
//! the descriptor, as in prim_socket_int.h. Every `unsafe` for that layout lives here.

use super::Requestor;
use super::esock_descriptor::{
    ESockDescriptor, ESockMeta, ESockMonitor, ESockRequestQueue, ESockRequestQueueElement,
    ESockRequestor, ErlNifBinary, ErlNifMonitor, ErlNifPid, INVALID_SOCKET, Socket,
};
use arinsal_etf::OwnedTerm as O;
use arinsal_nif::ErlNifEnv;
use arinsal_term::MagicBin;
use arinsal_term::{Term, to_owned};
use socket2::{SockAddr, SockRef};
use std::cell::UnsafeCell;
use std::ffi::{c_int, c_void};
use std::mem::size_of;
use std::os::fd::BorrowedFd;
use std::ptr;
use std::sync::Mutex;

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

fn with_callback_socket(data: *mut c_void, visit: impl FnOnce(&super::Sock)) {
    // SAFETY: the resource API holds a count around a registered stop or down callback.
    // `Sock` is transparent over the counted `MagicBin` borrowed for that call.
    unsafe {
        arinsal_nif::with_callback_resource(data, |owner| {
            visit(&*ptr::from_ref(owner).cast::<super::Sock>());
        });
    }
}

/// `MCREATE` for `descP->readMtx` / `writeMtx`.
pub(crate) fn create_mutex() -> *mut Mutex<()> {
    Box::into_raw(Box::new(Mutex::new(())))
}

/// The mutex `mtx` belongs to `owner` for the duration of that borrow.
pub(crate) fn mutex_ref(mtx: *mut Mutex<()>, owner: &ESockDescriptor) -> &Mutex<()> {
    let _ = owner;
    // SAFETY: `mtx` is a live mutex allocated in `esock_alloc_descriptor` and destroyed only
    // after `esock_dtor` has exclusive access to the payload, which outlives `owner`.
    unsafe { &*mtx }
}

/// `MDESTROY` for both descriptor mutexes.
pub(crate) fn destroy_mutexes(desc: &mut ESockDescriptor) {
    if !desc.write_mtx.is_null() {
        // SAFETY: destructor owns the payload; no other thread holds this mutex.
        drop(unsafe { Box::from_raw(desc.write_mtx) });
        desc.write_mtx = ptr::null_mut();
    }
    if !desc.read_mtx.is_null() {
        // SAFETY: destructor owns the payload; no other thread holds this mutex.
        drop(unsafe { Box::from_raw(desc.read_mtx) });
        desc.read_mtx = ptr::null_mut();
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
        pid: ErlNifPid { pid: 0 },
        mon: monitor_init(),
        env: ptr::null_mut(),
        r#ref: 0,
        sock: INVALID_SOCKET,
        data_p: ptr::null_mut(),
    }
}

pub(crate) fn store_pid(slot: &UnsafeCell<ErlNifPid>, pid: Option<&O>) {
    update(slot, |slot| set_pid(slot, pid));
}

pub(crate) fn load_pid(slot: &UnsafeCell<ErlNifPid>) -> Option<O> {
    pid_from_word(view(slot, |slot| slot.pid))
}

fn set_pid(slot: &mut ErlNifPid, pid: Option<&O>) {
    slot.pid = pid.map(pid_word).unwrap_or(0);
}

fn pid_word(pid: &O) -> usize {
    let O::Pid { id, serial, .. } = pid else {
        return 0;
    };
    Term::pid(*id, *serial)
        .map(|term| term.word() as usize)
        .unwrap_or(0)
}

fn pid_from_word(word: usize) -> Option<O> {
    if word == 0 {
        return None;
    }
    // SAFETY: `word` is a local pid immediate stored by `store_pid`.
    to_owned(unsafe { Term::from_raw_bits(word as u64) }).ok()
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

struct TermEnv {
    term: O,
}

pub(crate) fn store_env_term(env: &UnsafeCell<*mut c_void>, term: Option<&O>) {
    update(env, |env| set_env_term(env, term));
}

pub(crate) fn load_env_term(env: &UnsafeCell<*mut c_void>) -> Option<O> {
    get_env_term(view(env, |env| *env))
}

/// `descP->meta.env`, covered by `writeMtx`.
pub(crate) fn store_meta_env(meta: &UnsafeCell<ESockMeta>, term: Option<&O>) {
    update(meta, |meta| set_env_term(&mut meta.env, term));
}

/// `descP->meta.env`, covered by `writeMtx`.
pub(crate) fn load_meta_env(meta: &UnsafeCell<ESockMeta>) -> Option<O> {
    get_env_term(view(meta, |meta| meta.env))
}

fn set_env_term(env: &mut *mut c_void, term: Option<&O>) {
    free_env(*env);
    *env = match term {
        Some(term) => Box::into_raw(Box::new(TermEnv { term: term.clone() })).cast(),
        None => ptr::null_mut(),
    };
}

fn get_env_term(env: *mut c_void) -> Option<O> {
    if env.is_null() {
        return None;
    }
    // SAFETY: `env` is a `TermEnv` allocated by `set_env_term` and still owned by the field.
    Some(unsafe { &*env.cast::<TermEnv>() }.term.clone())
}

pub(crate) fn free_env(env: *mut c_void) {
    if env.is_null() {
        return;
    }
    // SAFETY: `env` is a unique `TermEnv` allocated by `store_env_term`.
    drop(unsafe { Box::from_raw(env.cast::<TermEnv>()) });
}

fn store_requestor(dst: &mut ESockRequestor, req: Requestor, sock: Socket) {
    set_pid(&mut dst.pid, Some(&req.pid));
    set_monitor(&mut dst.mon, req.mon);
    set_env_term(&mut dst.env, Some(&req.reference));
    dst.r#ref = 0;
    dst.sock = sock;
    dst.data_p = ptr::null_mut();
}

fn load_requestor(src: &ESockRequestor) -> Option<Requestor> {
    if src.env.is_null() && src.pid.pid == 0 {
        return None;
    }
    Some(Requestor {
        pid: pid_from_word(src.pid.pid)?,
        reference: get_env_term(src.env)?,
        mon: get_monitor(&src.mon),
    })
}

fn release_requestor(dst: &mut ESockRequestor) {
    free_env(dst.env);
    *dst = requestor_init();
}

pub(crate) fn load_current(
    requestor: &UnsafeCell<ESockRequestor>,
    pointer: &UnsafeCell<*mut ESockRequestor>,
) -> Option<Requestor> {
    if view(pointer, |p| p.is_null()) {
        return None;
    }
    view(requestor, load_requestor)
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

pub(crate) fn queue_search(queue: *mut ESockRequestQueue, pid: &O) -> bool {
    // SAFETY: the caller holds the mutex covering this queue.
    unsafe {
        let mut cur = (*queue).first;
        while !cur.is_null() {
            if let Some(req) = load_requestor(&(*cur).data)
                && req.pid == *pid
            {
                return true;
            }
            cur = (*cur).next_p;
        }
        false
    }
}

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
        let req = load_requestor(&element.data);
        release_requestor(&mut element.data);
        req
    }
}

pub(crate) fn queue_unqueue(
    queue: *mut ESockRequestQueue,
    pid: &O,
    reference: Option<&O>,
) -> Option<Requestor> {
    // SAFETY: the caller holds the mutex covering this queue.
    unsafe {
        let mut prev: *mut ESockRequestQueueElement = ptr::null_mut();
        let mut cur = (*queue).first;
        while !cur.is_null() {
            let req = load_requestor(&(*cur).data);
            let matched = req.as_ref().is_some_and(|req| {
                req.pid == *pid && reference.is_none_or(|reference| reference == &req.reference)
            });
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
                let req = load_requestor(&element.data);
                release_requestor(&mut element.data);
                return req;
            }
            prev = cur;
            cur = (*cur).next_p;
        }
        None
    }
}

pub(crate) fn queue_drain(queue: *mut ESockRequestQueue) -> Vec<Requestor> {
    let mut out = Vec::new();
    while let Some(req) = queue_pop(queue) {
        out.push(req);
    }
    out
}

pub(crate) fn free_queue(queue: *mut ESockRequestQueue) {
    let _ = queue_drain(queue);
}

/// `esock_recv_alloc_buf` on `descP->buf`; the caller holds `readMtx`.
pub(crate) fn recv_alloc_buf(buf: &UnsafeCell<ErlNifBinary>, size: usize) {
    update(buf, |buf| alloc_buf(buf, size));
}

/// `descP->buf` data and size; the caller holds `readMtx`.
pub(crate) fn recv_buf_ptr(buf: &UnsafeCell<ErlNifBinary>) -> (*mut u8, usize) {
    view(buf, |buf| (buf.data, buf.size))
}

/// `esock_recv_create_bin` from `descP->buf`; the caller holds `readMtx`.
pub(crate) fn recv_create_bin(buf: &UnsafeCell<ErlNifBinary>, size: usize) -> Vec<u8> {
    update(buf, |buf| create_bin(buf, size))
}

fn alloc_buf(buf: &mut ErlNifBinary, size: usize) {
    let old = buf.size;
    if buf.data.is_null() {
        let mut storage = vec![0u8; size];
        buf.data = storage.as_mut_ptr();
        std::mem::forget(storage);
        buf.size = size;
        return;
    }
    if old == size {
        return;
    }
    // SAFETY: `data` is the unique receive buffer allocated here.
    let mut storage = unsafe { Vec::from_raw_parts(buf.data, old, old) };
    storage.resize(size, 0);
    storage.shrink_to_fit();
    buf.data = storage.as_mut_ptr();
    buf.size = storage.len();
    std::mem::forget(storage);
}

fn create_bin(buf: &mut ErlNifBinary, size: usize) -> Vec<u8> {
    let (data, buffer_size) = (buf.data, buf.size);
    if data.is_null() {
        return vec![0u8; size];
    }
    if size >= (buffer_size & !4095) || size >= (buffer_size >> 1) + (buffer_size >> 2) {
        // SAFETY: hand off the unique receive allocation.
        let mut binary = unsafe { Vec::from_raw_parts(data, buffer_size, buffer_size) };
        buf.data = ptr::null_mut();
        buf.size = 0;
        binary.truncate(size);
        binary.shrink_to_fit();
        binary
    } else {
        // SAFETY: `readMtx` covers `buf`; copy out of the unique receive allocation.
        unsafe { std::slice::from_raw_parts(data, size) }.to_vec()
    }
}

fn free_buf(buf: &mut ErlNifBinary) {
    if buf.data.is_null() {
        return;
    }
    let size = buf.size;
    // SAFETY: destructor owns the receive allocation.
    drop(unsafe { Vec::from_raw_parts(buf.data, size, size) });
    buf.data = ptr::null_mut();
    buf.size = 0;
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
    if !desc.sendfile_counters_p.is_null() {
        // SAFETY: unique sendfile counter block allocated with the descriptor.
        drop(unsafe { Box::from_raw(desc.sendfile_counters_p) });
        desc.sendfile_counters_p = ptr::null_mut();
    }
    let sendfile = desc.sendfile_handle.get_mut();
    if *sendfile != INVALID_SOCKET {
        close_fd(*sendfile);
        *sendfile = INVALID_SOCKET;
    }
    set_env_term(desc.close_env.get_mut(), None);
    set_env_term(&mut desc.meta.get_mut().env, None);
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
    if let Ok(pid) = to_owned(pid) {
        with_callback_socket(obj, |socket| {
            super::lifecycle::essio_down(env, socket, &pid, id)
        });
    }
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

/// `enif_send(env, pid, NULL, msg)`.
pub(crate) fn enif_send(env: *mut ErlNifEnv, pid: &Term, msg: Term) -> bool {
    // SAFETY: the VM exports the OTP C ABI symbol; `pid` is a live local pid and `msg` was
    // built in `env`.
    unsafe { c_enif_send(env.cast(), pid, ptr::null_mut(), msg) != 0 }
}

/// `sock_getopt(sock, level, opt, NULL, NULL)`.
pub(crate) fn getsockopt_no_buffer(fd: i32, level: c_int, opt: c_int) -> c_int {
    // SAFETY: getsockopt accepts NULL optval and optlen; the kernel validates them.
    unsafe { libc::getsockopt(fd, level, opt, ptr::null_mut(), ptr::null_mut()) }
}
