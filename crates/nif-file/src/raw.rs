//! The raw side of the `prim_file` NIF library: the `efile` resource payload, the NIF ABI
//! (argument vector, callback data, binaries, `enif_self`/`enif_send`) and the libc calls of
//! unix_prim_file.c. Every `unsafe` of the crate is here; the callers see a safe API.
// Port of the C-ABI side of erts/emulator/nifs/common/prim_file_nif.c,
// erts/emulator/nifs/common/prim_file_nif.h and erts/emulator/nifs/unix/unix_prim_file.c,
// OTP-29.1.1.

use std::cell::UnsafeCell;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::io::{IoSlice, IoSliceMut};
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};

use arinsal_nif::{ErlNifBinary, ErlNifEnv, ErlNifIOVec, SysIOVec, enif_inspect_iovec};
use arinsal_term::Term;

/// `ErlNifMonitor`.
pub(crate) type ErlNifMonitor = [u8; 32];

/// `efile_data_t`.
// Port of erts/emulator/nifs/common/prim_file_nif.h (efile_data_t), OTP-29.1.1. `posix_errno`
// is a plain int in erts, written only by the operation that holds the handle BUSY; the
// atomic with relaxed ordering is that plain store on a shared object.
#[repr(C)]
pub(crate) struct EfileData {
    pub(crate) state: AtomicU32,
    pub(crate) posix_errno: AtomicI32,
    pub(crate) modes: u32,
    monitor: UnsafeCell<ErlNifMonitor>,
}

/// `efile_unix_t`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:67-70 (efile_unix_t), OTP-29.1.1.
#[repr(C)]
pub(crate) struct EfileUnix {
    pub(crate) common: EfileData,
    pub(crate) fd: AtomicI32,
}

/// `efile_data_t *d`: a pointer to the payload of a live `efile` resource.
#[derive(Clone, Copy)]
pub(crate) struct Efile(NonNull<EfileUnix>);

impl Deref for Efile {
    type Target = EfileUnix;
    fn deref(&self) -> &EfileUnix {
        // SAFETY: an `Efile` is made only from an `efile` resource payload written by
        // `alloc_efile`; the resource is kept by the term the NIF got, by the reference
        // `efile_open` took (released by `efile_close`) or by the callback's caller.
        unsafe { self.0.as_ref() }
    }
}

/// `enif_alloc_resource(nif_type, sizeof(efile_unix_t))` with `u->fd = fd` and
/// `EFILE_INIT_RESOURCE(&u->common, modes)`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:180-183 (efile_open) and :194-197
// (efile_from_fd), OTP-29.1.1.
pub(crate) fn alloc_efile(nif_type: *mut c_void, fd: c_int, modes: u32) -> Efile {
    let u = arinsal_nif::enif_alloc_resource(nif_type, size_of::<EfileUnix>()).cast::<EfileUnix>();
    let u = NonNull::new(u).expect("enif_alloc_resource never fails");
    assert!(u.is_aligned());
    // SAFETY: the resource has `size_of::<EfileUnix>()` aligned, unused bytes at `u`.
    unsafe {
        u.write(EfileUnix {
            common: EfileData {
                state: AtomicU32::new(crate::prim_file_nif::EFILE_STATE_IDLE),
                posix_errno: AtomicI32::new(0),
                modes,
                monitor: UnsafeCell::new([0; 32]),
            },
            fd: AtomicI32::new(fd),
        })
    };
    Efile(u)
}

/// `enif_get_resource(env, opaque, efile_resource_type, (void **)d)`.
// Port of erts/emulator/nifs/common/prim_file_nif.c:308-310 (get_file_data), OTP-29.1.1.
pub(crate) fn get_file_data(
    env: *mut ErlNifEnv,
    opaque: Term,
    nif_type: *mut c_void,
) -> Option<Efile> {
    let mut d = std::ptr::null_mut();
    if arinsal_nif::enif_get_resource(env, opaque, nif_type, &mut d) == 0 {
        return None;
    }
    NonNull::new(d.cast()).map(Efile)
}

/// The `obj` a resource callback of the `efile` type receives.
pub(crate) fn callback_object(obj: *mut c_void) -> Efile {
    Efile(NonNull::new(obj.cast()).expect("resource callbacks get their object"))
}

/// `enif_make_resource(env, d)`.
pub(crate) fn make_resource(env: *mut ErlNifEnv, d: Efile) -> Term {
    arinsal_nif::enif_make_resource(env, d.0.as_ptr().cast())
}

/// `enif_release_resource(d)`.
pub(crate) fn release_resource(d: Efile) {
    arinsal_nif::enif_release_resource(d.0.as_ptr().cast())
}

/// `enif_monitor_process(env, d, pid, &d->monitor)`.
pub(crate) fn monitor_process(env: *mut ErlNifEnv, d: Efile, pid: &Term) -> c_int {
    arinsal_nif::enif_monitor_process(env, d.0.as_ptr().cast(), pid, d.common.monitor.get())
}

/// `enif_demonitor_process(env, d, &d->monitor)`.
pub(crate) fn demonitor_process(env: *mut ErlNifEnv, d: Efile) -> c_int {
    arinsal_nif::enif_demonitor_process(env, d.0.as_ptr().cast(), d.common.monitor.get())
}

unsafe extern "C" {
    #[link_name = "enif_self"]
    fn c_enif_self(env: *mut c_void, pid: *mut Term) -> *mut Term;
    #[link_name = "enif_send"]
    fn c_enif_send(env: *mut c_void, pid: *const Term, msg_env: *mut c_void, msg: Term) -> c_int;
}

/// `enif_self(env, &pid)`: the calling process, or `None` outside a process environment.
pub(crate) fn enif_self(env: *mut ErlNifEnv) -> Option<Term> {
    let mut pid = Term::NIL;
    // SAFETY: the VM exports the OTP C ABI symbol; `env` is the caller's environment and
    // `pid` writable storage for one term.
    let out = unsafe { c_enif_self(env.cast(), &mut pid) };
    (!out.is_null()).then_some(pid)
}

/// `enif_send(env, pid, msg_env, msg)`.
pub(crate) fn enif_send(
    env: *mut ErlNifEnv,
    pid: &Term,
    msg_env: *mut ErlNifEnv,
    msg: Term,
) -> bool {
    // SAFETY: the VM exports the OTP C ABI symbol; `pid` is a local pid and `msg` was built
    // in `msg_env` (or `env` when it is null).
    unsafe { c_enif_send(env.cast(), pid, msg_env.cast(), msg) != 0 }
}

/// A `static ERL_NIF_TERM am_*` slot set in `load`.
pub(crate) struct StaticTerm(AtomicU64);

impl StaticTerm {
    pub(crate) const fn new() -> Self {
        Self(AtomicU64::new(0))
    }
    pub(crate) fn set(&self, term: Term) {
        self.0.store(term.word(), Ordering::Relaxed)
    }
    pub(crate) fn get(&self) -> Term {
        // SAFETY: the slot holds an atom or a local pid, immediates that need no heap.
        unsafe { Term::from_raw_bits(self.0.load(Ordering::Relaxed)) }
    }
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

/// `*priv_data = value` in a load or upgrade callback.
pub(crate) fn put_priv(priv_data: *mut *mut c_void, value: *mut c_void) {
    if !priv_data.is_null() {
        // SAFETY: the emulator passes a writable `void **priv_data` to the callback.
        unsafe { priv_data.write(value) }
    }
}

/// `*priv_data` in an upgrade callback.
pub(crate) fn get_priv(priv_data: *mut *mut c_void) -> *mut c_void {
    if priv_data.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: the emulator passes a readable `void **priv_data` to the callback.
    unsafe { priv_data.read() }
}

/// `struct prim_file_nif_dyncall`.
// Port of erts/emulator/nifs/common/prim_file_nif_dyncall.h, OTP-29.1.1.
#[repr(C)]
pub struct PrimFileNifDyncall {
    /// `enum prim_file_nif_dyncall_op op`.
    pub op: c_int,
    /// 0 for success.
    pub result: c_int,
}

/// `struct prim_file_nif_dyncall_dup`.
// Port of erts/emulator/nifs/common/prim_file_nif_dyncall.h, OTP-29.1.1.
#[repr(C)]
pub struct PrimFileNifDyncallDup {
    /// `prim_file_nif_dyncall_dup`.
    pub op: c_int,
    /// 0 for success, errno for failure.
    pub result: c_int,
    /// `ErlNifEvent handle`: the duplicated descriptor.
    pub handle: c_int,
}

/// `enum prim_file_nif_dyncall_op`: `prim_file_nif_dyncall_dup`.
pub const PRIM_FILE_NIF_DYNCALL_DUP: c_int = 0;

/// The `struct prim_file_nif_dyncall *` passed as `data` to the dyncall callback.
pub(crate) fn dyncall_data<'a>(data: *mut c_void) -> &'a mut PrimFileNifDyncall {
    // SAFETY: `enif_dynamic_resource_call` passes the caller's `struct prim_file_nif_dyncall`
    // (or a struct that starts with it), live and exclusive for the call.
    unsafe { &mut *data.cast::<PrimFileNifDyncall>() }
}

/// The `struct prim_file_nif_dyncall_dup *` behind `data` when its `op` is the dup call.
pub(crate) fn dyncall_dup_data<'a>(data: *mut c_void) -> &'a mut PrimFileNifDyncallDup {
    // SAFETY: the caller checked `op == prim_file_nif_dyncall_dup`, which promises the
    // `struct prim_file_nif_dyncall_dup` layout, live and exclusive for the call.
    unsafe { &mut *data.cast::<PrimFileNifDyncallDup>() }
}

/// The bytes of `bin` (`bin->data[0..bin->size]`).
pub(crate) fn binary_bytes(bin: &ErlNifBinary) -> &[u8] {
    if bin.size == 0 {
        return &[];
    }
    // SAFETY: an allocated or inspected ErlNifBinary has `size` readable bytes at `data`.
    unsafe { std::slice::from_raw_parts(bin.data, bin.size) }
}

/// The writable bytes of `bin`, allocated by `enif_alloc_binary`.
pub(crate) fn binary_bytes_mut(bin: &mut ErlNifBinary) -> &mut [u8] {
    if bin.size == 0 {
        return &mut [];
    }
    // SAFETY: a binary from enif_alloc_binary/enif_realloc_binary owns `size` writable
    // bytes at `data`, exclusively until enif_make_binary or enif_release_binary.
    unsafe { std::slice::from_raw_parts_mut(bin.data, bin.size) }
}

/// A new binary of `env` holding `bytes`: `enif_make_new_binary` and `memcpy`.
pub(crate) fn make_new_binary(env: *mut ErlNifEnv, bytes: &[u8]) -> Term {
    let mut term = Term::NIL;
    let data = arinsal_nif::enif_make_new_binary(env, bytes.len(), &mut term);
    assert!(!data.is_null() || bytes.is_empty());
    if !bytes.is_empty() {
        // SAFETY: enif_make_new_binary returned `bytes.len()` writable bytes at `data`.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len()) };
    }
    term
}

/// `enif_inspect_iovec(env, 64, list, &tail, &input)` with an inline `ErlNifIOVec`, the
/// vector handed to `write` while the inspected argument is live.
// Port of erts/emulator/nifs/common/prim_file_nif.c (write_nif_impl, pwrite_nif_impl),
// OTP-29.1.1.
pub(crate) fn with_iovec<R>(
    env: *mut ErlNifEnv,
    list: Term,
    write: impl FnOnce(&mut [IoSlice<'_>], Term) -> R,
) -> Option<R> {
    const {
        assert!(size_of::<SysIOVec>() == size_of::<IoSlice<'_>>());
        assert!(align_of::<SysIOVec>() == align_of::<IoSlice<'_>>());
    }
    let mut storage = ErlNifIOVec::prealloc();
    let mut input = &raw mut storage;
    let mut tail = Term::NIL;
    if enif_inspect_iovec(env, 64, list, &mut tail, &mut input) == 0 {
        return None;
    }
    // SAFETY: inspection succeeded, so `input` points to the exclusive writable inline or
    // environment table. IoSlice and SysIOVec both have the Unix iovec ABI. All entries
    // point to readable argument or environment-owned bytes until the callback returns.
    let iov = unsafe {
        std::slice::from_raw_parts_mut((*input).iov.cast::<IoSlice<'_>>(), (*input).iovcnt as usize)
    };
    Some(write(iov, tail))
}

/// `efile_path_t`: an inspected path binary that `has_invalid_null_termination` accepted,
/// so `data` is a NUL-terminated C string.
pub(crate) struct EfilePath(ErlNifBinary);

impl EfilePath {
    /// `path` unless `has_invalid_null_termination(path)`.
    // Port of erts/emulator/nifs/unix/unix_prim_file.c:72-90 (has_invalid_null_termination),
    // OTP-29.1.1.
    pub(crate) fn new(path: ErlNifBinary) -> Option<Self> {
        let bytes = binary_bytes(&path);
        let null_pos = bytes.iter().position(|&b| b == 0)?;
        // prim_file:internal_name2native sometimes feeds us data that is "doubly"
        // NUL-terminated, so we'll accept any number of trailing NULs so long as they aren't
        // interrupted by anything else.
        bytes[null_pos..]
            .iter()
            .all(|&b| b == 0)
            .then_some(Self(path))
    }
    fn c_str(&self) -> *const c_char {
        self.0.data.cast()
    }
    /// The path up to its NUL (`(const char*)path->data`).
    pub(crate) fn to_c_str(&self) -> &CStr {
        // SAFETY: `new` checked that the bytes hold a NUL.
        unsafe { CStr::from_ptr(self.c_str()) }
    }
}

/// `errno` of the calling thread.
pub(crate) fn errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// `IOV_MAX` (limits.h): 1024 on Linux and macOS.
const IOV_MAX: usize = 1024;

/// `open(path, flags, mode)`.
pub(crate) fn open(path: &EfilePath, flags: c_int, mode: c_int) -> c_int {
    // SAFETY: `path` is a NUL-terminated C string; the kernel validates the rest.
    unsafe { libc::open(path.c_str(), flags, mode as libc::c_uint) }
}

/// `close(fd)`.
pub(crate) fn close(fd: c_int) -> c_int {
    // SAFETY: closing a descriptor number touches no Rust memory; the kernel validates it.
    unsafe { libc::close(fd) }
}

/// `dup(fd)`.
pub(crate) fn dup(fd: c_int) -> c_int {
    // SAFETY: dup only reads the descriptor number; the kernel validates it.
    unsafe { libc::dup(fd) }
}

/// `fcntl(fd, F_GETFL)`.
pub(crate) fn fcntl_getfl(fd: c_int) -> c_int {
    // SAFETY: F_GETFL takes no argument and writes no memory.
    unsafe { libc::fcntl(fd, libc::F_GETFL) }
}

/// `readv(fd, iov, MIN(IOV_MAX, iovlen))`.
pub(crate) fn readv(fd: c_int, iov: &mut [IoSliceMut<'_>]) -> isize {
    let count = iov.len().min(IOV_MAX) as c_int;
    // SAFETY: IoSliceMut has the iovec ABI and every entry is a writable slice.
    unsafe { libc::readv(fd, iov.as_ptr().cast(), count) }
}

/// `read(fd, buf, len)`.
pub(crate) fn read(fd: c_int, buf: &mut [u8]) -> isize {
    // SAFETY: `buf` is writable for its length.
    unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) }
}

/// `writev(fd, iov, MIN(IOV_MAX, iovlen))`.
pub(crate) fn writev(fd: c_int, iov: &[IoSlice<'_>]) -> isize {
    let count = iov.len().min(IOV_MAX) as c_int;
    // SAFETY: IoSlice has the iovec ABI and every entry is a readable slice.
    unsafe { libc::writev(fd, iov.as_ptr().cast(), count) }
}

/// `write(fd, buf, len)`.
pub(crate) fn write(fd: c_int, buf: &[u8]) -> isize {
    // SAFETY: `buf` is readable for its length.
    unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) }
}

/// `preadv(fd, iov, MIN(IOV_MAX, iovlen), offset)`.
pub(crate) fn preadv(fd: c_int, iov: &mut [IoSliceMut<'_>], offset: i64) -> isize {
    let count = iov.len().min(IOV_MAX) as c_int;
    // SAFETY: IoSliceMut has the iovec ABI and every entry is a writable slice.
    unsafe { libc::preadv(fd, iov.as_ptr().cast(), count, offset as libc::off_t) }
}

/// `pwritev(fd, iov, MIN(IOV_MAX, iovlen), offset)`.
pub(crate) fn pwritev(fd: c_int, iov: &[IoSlice<'_>], offset: i64) -> isize {
    let count = iov.len().min(IOV_MAX) as c_int;
    // SAFETY: IoSlice has the iovec ABI and every entry is a readable slice.
    unsafe { libc::pwritev(fd, iov.as_ptr().cast(), count, offset as libc::off_t) }
}

/// `lseek(fd, offset, whence)`.
pub(crate) fn lseek(fd: c_int, offset: i64, whence: c_int) -> i64 {
    // SAFETY: lseek touches no Rust memory.
    unsafe { libc::lseek(fd, offset as libc::off_t, whence) as i64 }
}

/// `fsync(fd)`.
#[cfg(not(target_vendor = "apple"))]
pub(crate) fn fsync(fd: c_int) -> c_int {
    // SAFETY: fsync touches no Rust memory.
    unsafe { libc::fsync(fd) }
}

/// `fdatasync(fd)`.
#[cfg(not(target_vendor = "apple"))]
pub(crate) fn fdatasync(fd: c_int) -> c_int {
    // SAFETY: fdatasync touches no Rust memory.
    unsafe { libc::fdatasync(fd) }
}

/// `fcntl(fd, F_BARRIERFSYNC)`.
#[cfg(target_vendor = "apple")]
pub(crate) fn fcntl_barrierfsync(fd: c_int) -> c_int {
    // SAFETY: F_BARRIERFSYNC takes no argument and writes no memory.
    unsafe { libc::fcntl(fd, libc::F_BARRIERFSYNC) }
}

/// `posix_fadvise(fd, offset, length, advice)`.
#[cfg(target_os = "linux")]
pub(crate) fn posix_fadvise(fd: c_int, offset: i64, length: i64, advice: c_int) -> c_int {
    // SAFETY: posix_fadvise touches no Rust memory.
    unsafe { libc::posix_fadvise(fd, offset as libc::off_t, length as libc::off_t, advice) }
}

/// `fallocate(fd, 0, offset, length)`.
#[cfg(target_os = "linux")]
pub(crate) fn fallocate(fd: c_int, offset: i64, length: i64) -> c_int {
    // SAFETY: fallocate touches no Rust memory.
    unsafe { libc::fallocate(fd, 0, offset as libc::off_t, length as libc::off_t) }
}

/// `posix_fallocate(fd, offset, length)`.
#[cfg(target_os = "linux")]
pub(crate) fn posix_fallocate(fd: c_int, offset: i64, length: i64) -> c_int {
    // SAFETY: posix_fallocate touches no Rust memory.
    unsafe { libc::posix_fallocate(fd, offset as libc::off_t, length as libc::off_t) }
}

/// `fcntl(fd, F_PREALLOCATE, fs)`.
#[cfg(target_vendor = "apple")]
pub(crate) fn fcntl_preallocate(fd: c_int, fs: &mut libc::fstore_t) -> c_int {
    // SAFETY: `fs` is an initialized, writable fstore_t.
    unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, std::ptr::from_mut(fs)) }
}

/// `ftruncate(fd, length)`.
pub(crate) fn ftruncate(fd: c_int, length: i64) -> c_int {
    // SAFETY: ftruncate touches no Rust memory.
    unsafe { libc::ftruncate(fd, length as libc::off_t) }
}

/// A zeroed `struct stat`.
pub(crate) fn stat_buf() -> libc::stat {
    // SAFETY: `struct stat` is plain integers, for which all-zero bytes are valid.
    unsafe { std::mem::zeroed() }
}

/// `stat(path, data)`.
pub(crate) fn stat(path: &EfilePath, data: &mut libc::stat) -> c_int {
    // SAFETY: `path` is a NUL-terminated C string and `data` a writable `struct stat`.
    unsafe { libc::stat(path.c_str(), data) }
}

/// `stat(".", data)`.
pub(crate) fn stat_cwd(data: &mut libc::stat) -> c_int {
    // SAFETY: "." is a C string and `data` a writable `struct stat`.
    unsafe { libc::stat(c".".as_ptr(), data) }
}

/// `lstat(path, data)`.
pub(crate) fn lstat(path: &EfilePath, data: &mut libc::stat) -> c_int {
    // SAFETY: `path` is a NUL-terminated C string and `data` a writable `struct stat`.
    unsafe { libc::lstat(path.c_str(), data) }
}

/// `fstat(fd, data)`.
pub(crate) fn fstat(fd: c_int, data: &mut libc::stat) -> c_int {
    // SAFETY: `data` is a writable `struct stat`.
    unsafe { libc::fstat(fd, data) }
}

/// `access(path, mode)`.
pub(crate) fn access(path: &EfilePath, mode: c_int) -> c_int {
    // SAFETY: `path` is a NUL-terminated C string.
    unsafe { libc::access(path.c_str(), mode) }
}

/// `geteuid()`.
pub(crate) fn geteuid() -> libc::uid_t {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

/// `getegid()`.
pub(crate) fn getegid() -> libc::gid_t {
    // SAFETY: getegid has no preconditions.
    unsafe { libc::getegid() }
}

/// `chmod(path, mode)`.
pub(crate) fn chmod(path: &EfilePath, mode: libc::mode_t) -> c_int {
    // SAFETY: `path` is a NUL-terminated C string.
    unsafe { libc::chmod(path.c_str(), mode) }
}

/// `chown(path, owner, group)`.
pub(crate) fn chown(path: &EfilePath, owner: libc::uid_t, group: libc::gid_t) -> c_int {
    // SAFETY: `path` is a NUL-terminated C string.
    unsafe { libc::chown(path.c_str(), owner, group) }
}

/// `utime(path, tval)`.
pub(crate) fn utime(path: &EfilePath, tval: &libc::utimbuf) -> c_int {
    // SAFETY: `path` is a NUL-terminated C string and `tval` a readable utimbuf.
    unsafe { libc::utime(path.c_str(), tval) }
}

/// `readlink(path, buf, bufsize)`.
pub(crate) fn readlink(path: &EfilePath, buf: &mut [u8]) -> isize {
    // SAFETY: `path` is a NUL-terminated C string and `buf` writable for its length.
    unsafe { libc::readlink(path.c_str(), buf.as_mut_ptr().cast(), buf.len()) }
}

/// `rename(old_path, new_path)`.
pub(crate) fn rename(old_path: &EfilePath, new_path: &EfilePath) -> c_int {
    // SAFETY: both paths are NUL-terminated C strings.
    unsafe { libc::rename(old_path.c_str(), new_path.c_str()) }
}

/// `link(existing_path, new_path)`.
pub(crate) fn link(existing_path: &EfilePath, new_path: &EfilePath) -> c_int {
    // SAFETY: both paths are NUL-terminated C strings.
    unsafe { libc::link(existing_path.c_str(), new_path.c_str()) }
}

/// `symlink(existing_path, new_path)`.
pub(crate) fn symlink(existing_path: &EfilePath, new_path: &EfilePath) -> c_int {
    // SAFETY: both paths are NUL-terminated C strings.
    unsafe { libc::symlink(existing_path.c_str(), new_path.c_str()) }
}

/// `mkdir(path, mode)`.
pub(crate) fn mkdir(path: &EfilePath, mode: libc::mode_t) -> c_int {
    // SAFETY: `path` is a NUL-terminated C string.
    unsafe { libc::mkdir(path.c_str(), mode) }
}

/// `unlink(path)`.
pub(crate) fn unlink(path: &EfilePath) -> c_int {
    // SAFETY: `path` is a NUL-terminated C string.
    unsafe { libc::unlink(path.c_str()) }
}

/// `rmdir(path)`.
pub(crate) fn rmdir(path: &EfilePath) -> c_int {
    // SAFETY: `path` is a NUL-terminated C string.
    unsafe { libc::rmdir(path.c_str()) }
}

/// `chdir(path)`.
pub(crate) fn chdir(path: &EfilePath) -> c_int {
    // SAFETY: `path` is a NUL-terminated C string.
    unsafe { libc::chdir(path.c_str()) }
}

/// `getcwd(buf, size) != NULL`.
pub(crate) fn getcwd(buf: &mut [u8]) -> bool {
    // SAFETY: `buf` is writable for its length.
    !unsafe { libc::getcwd(buf.as_mut_ptr().cast(), buf.len()) }.is_null()
}

/// `DIR *dir_stream`.
pub(crate) struct DirStream(NonNull<libc::DIR>);

/// `opendir(path)`.
pub(crate) fn opendir(path: &EfilePath) -> Option<DirStream> {
    // SAFETY: `path` is a NUL-terminated C string.
    NonNull::new(unsafe { libc::opendir(path.c_str()) }).map(DirStream)
}

/// `readdir(dir_stream)->d_name`, until the end of the stream.
pub(crate) fn readdir(dir_stream: &mut DirStream) -> Option<&CStr> {
    // SAFETY: the stream is open; the entry stays valid until the next readdir/closedir,
    // which the borrow of `dir_stream` excludes.
    let entry = unsafe { libc::readdir(dir_stream.0.as_ptr()) };
    if entry.is_null() {
        return None;
    }
    // SAFETY: `d_name` of a returned entry is a NUL-terminated name.
    Some(unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) })
}

/// `closedir(dir_stream)`.
pub(crate) fn closedir(dir_stream: DirStream) {
    // SAFETY: the stream is open and consumed here.
    unsafe { libc::closedir(dir_stream.0.as_ptr()) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_nif::NifMessageEnv;
    use arinsal_term::{ProcessHeap, TermBuilder};
    use similar_asserts::assert_eq;

    #[test]
    fn write_iovec_references_aligned_refc_and_copies_other_bytes() {
        arinsal_vm::ensure_nif_exports();
        arinsal_difftest::start_test_allocators();
        let mut heap = ProcessHeap::with_words(1024);
        let mut builder = TermBuilder::new(&mut heap);
        let refc = builder.binary(&[0x5a; 128]);
        let small = builder.binary(b"small");
        let empty = builder.binary(b"");
        let mut bytes = [0; 128];
        bytes[..3].copy_from_slice(&[0xaa, 0xcc, 0xf0]);
        let source = builder.binary(&bytes);
        let unaligned = builder.sub_binary(source, 3, 16).unwrap();
        let mut list = Term::NIL;
        for item in [refc, unaligned, small, empty, refc] {
            list = builder.cons(item, list);
        }
        let base =
            arinsal_term::erl_bits::with_binary_bytes(refc, |view| view.bytes().as_ptr()).unwrap();
        let mut env = NifMessageEnv::new();
        with_iovec(env.env(), list, |iov, tail| {
            assert_eq!(tail, Term::NIL);
            assert_eq!(iov.len(), 4);
            assert_eq!(iov[0].as_ptr(), base);
            assert_eq!(iov[0].len(), 128);
            assert_eq!(&*iov[1], b"small");
            assert_eq!(&*iov[2], &[0x56, 0x67]);
            assert_eq!(iov[3].as_ptr(), base);
        })
        .unwrap();
    }
}
