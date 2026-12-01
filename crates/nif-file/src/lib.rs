//! OTP 29.1.1 `prim_file` NIF library, linked into the executable as a static NIF library.
//!
//! [`prim_file_nif_init`] returns the library's `ErlNifEntry` (`ERL_NIF_INIT(prim_file, ...)`),
//! which the emulator's `erts_static_nif_tab` lists; `erlang:load_nif/2` from `prim_file` binds
//! it through the same path as a dynamic library. File handles are `efile` resources.
#[cfg(test)]
use arinsal_term_test_symbols as _;
// Port of erts/emulator/nifs/common/prim_file_nif.c and
// erts/emulator/nifs/unix/unix_prim_file.c, OTP-29.1.1.

mod iovec;
mod raw;

use std::ffi::{CStr, OsStr, c_int, c_void};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicPtr, Ordering};

use arinsal_etf::OwnedTerm as O;
use arinsal_nif::{ERL_NIF_DIRTY_JOB_IO_BOUND, ErlNifEntry, ErlNifEnv, ErlNifFunc};
use arinsal_term::{Term, to_owned};

/// `efile_resource_type`.
// Port of erts/emulator/nifs/common/prim_file_nif.c:43 (efile_resource_type), OTP-29.1.1.
static EFILE_RESOURCE_TYPE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

const IO: u32 = ERL_NIF_DIRTY_JOB_IO_BOUND;

/// `nif_funcs`.
// Port of erts/emulator/nifs/common/prim_file_nif.c:177-219 (nif_funcs), OTP-29.1.1.
static NIF_FUNCS: [ErlNifFunc; 33] = [
    // File handle ops
    ErlNifFunc::new(c"open_nif", 2, open_nif, IO),
    ErlNifFunc::new(c"close_nif", 1, close_nif, IO),
    ErlNifFunc::new(c"read_nif", 2, read_nif, IO),
    ErlNifFunc::new(c"write_nif", 2, write_nif, IO),
    ErlNifFunc::new(c"pread_nif", 3, pread_nif, IO),
    ErlNifFunc::new(c"pwrite_nif", 3, pwrite_nif, IO),
    ErlNifFunc::new(c"seek_nif", 3, seek_nif, IO),
    ErlNifFunc::new(c"sync_nif", 2, sync_nif, IO),
    ErlNifFunc::new(c"truncate_nif", 1, truncate_nif, IO),
    ErlNifFunc::new(c"allocate_nif", 3, allocate_nif, IO),
    ErlNifFunc::new(c"advise_nif", 4, advise_nif, IO),
    ErlNifFunc::new(c"read_handle_info_nif", 1, read_handle_info_nif, IO),
    // Filesystem ops
    ErlNifFunc::new(c"make_hard_link_nif", 2, make_hard_link_nif, IO),
    ErlNifFunc::new(c"make_soft_link_nif", 2, make_soft_link_nif, IO),
    ErlNifFunc::new(c"rename_nif", 2, rename_nif, IO),
    ErlNifFunc::new(c"read_info_nif", 2, read_info_nif, IO),
    ErlNifFunc::new(c"set_permissions_nif", 2, set_permissions_nif, IO),
    ErlNifFunc::new(c"set_owner_nif", 3, set_owner_nif, IO),
    ErlNifFunc::new(c"set_time_nif", 4, set_time_nif, IO),
    ErlNifFunc::new(c"read_link_nif", 1, read_link_nif, IO),
    ErlNifFunc::new(c"list_dir_nif", 1, list_dir_nif, IO),
    ErlNifFunc::new(c"make_dir_nif", 1, make_dir_nif, IO),
    ErlNifFunc::new(c"del_file_nif", 1, del_file_nif, IO),
    ErlNifFunc::new(c"del_dir_nif", 1, del_dir_nif, IO),
    ErlNifFunc::new(c"get_device_cwd_nif", 1, get_device_cwd_nif, IO),
    ErlNifFunc::new(c"set_cwd_nif", 1, set_cwd_nif, IO),
    ErlNifFunc::new(c"get_cwd_nif", 0, get_cwd_nif, IO),
    // These operations are equivalent to chained calls of other operations, but have
    // been moved down to avoid excessive rescheduling.
    ErlNifFunc::new(c"ipread_s32bu_p32bu_nif", 3, ipread_s32bu_p32bu_nif, IO),
    ErlNifFunc::new(c"read_file_nif", 1, read_file_nif, IO),
    // Internal ops.
    ErlNifFunc::new(c"get_handle_nif", 1, get_handle_nif, 0),
    ErlNifFunc::new(c"delayed_close_nif", 1, delayed_close_nif, IO),
    ErlNifFunc::new(c"altname_nif", 1, altname_nif, IO),
    ErlNifFunc::new(c"file_desc_to_ref_nif", 1, file_desc_to_ref_nif, IO),
];

// Port of erts/emulator/nifs/common/prim_file_nif.c:221 (ERL_NIF_INIT), OTP-29.1.1.
static ENTRY: ErlNifEntry = ErlNifEntry::new(
    c"prim_file",
    &NIF_FUNCS,
    Some(load),
    Some(upgrade),
    Some(unload),
);

/// `prim_file_nif_init`: the entry of the static `prim_file` library.
// Port of erts/emulator/beam/erl_nif.h:403-404 (ERL_NIF_INIT_DECL with STATIC_ERLANG_NIF),
// OTP-29.1.1.
pub fn prim_file_nif_init() -> &'static ErlNifEntry {
    &ENTRY
}

/// The atoms `load` creates.
// Port of erts/emulator/nifs/common/prim_file_nif.c:237-275 (load), OTP-29.1.1.
const LOAD_ATOMS: [&CStr; 28] = [
    c"close",
    c"ok",
    c"error",
    c"continue",
    c"read",
    c"write",
    c"exclusive",
    c"append",
    c"sync",
    c"skip_type_check",
    c"directory",
    c"read_write",
    c"none",
    c"normal",
    c"random",
    c"sequential",
    c"will_need",
    c"dont_need",
    c"no_reuse",
    c"device",
    c"directory",
    c"regular",
    c"symlink",
    c"other",
    c"file_info",
    c"bof",
    c"cur",
    c"eof",
];

// Port of erts/emulator/nifs/common/prim_file_nif.c:229-285 (load), OTP-29.1.1.
extern "C" fn load(env: *mut ErlNifEnv, priv_data: *mut *mut c_void, _pid: Term) -> c_int {
    for name in LOAD_ATOMS {
        arinsal_nif::enif_make_atom(env, name.as_ptr());
    }
    let mut tried = 0;
    let kind = arinsal_nif::enif_open_resource_type(
        env,
        std::ptr::null(),
        c"efile".as_ptr(),
        Some(raw::efile_dtor),
        1, // ERL_NIF_RT_CREATE
        &mut tried,
    );
    EFILE_RESOURCE_TYPE.store(kind, Ordering::Release);
    raw::put_priv(priv_data, std::ptr::null_mut());
    0
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:287-290 (unload), OTP-29.1.1.
extern "C" fn unload(_env: *mut ErlNifEnv, _priv_data: *mut c_void) {}

// Port of erts/emulator/nifs/common/prim_file_nif.c:292-306 (upgrade), OTP-29.1.1.
extern "C" fn upgrade(
    env: *mut ErlNifEnv,
    priv_data: *mut *mut c_void,
    old_priv_data: *mut *mut c_void,
    load_info: Term,
) -> c_int {
    if !raw::get_priv(old_priv_data).is_null() || !raw::get_priv(priv_data).is_null() {
        return -1;
    }
    if load(env, priv_data, load_info) != 0 {
        return -1;
    }
    0
}

/// The descriptor of the open file of the `efile` resource `handle` (the binary
/// `get_handle_nif` returns), for `prim_socket` sendfile.
pub fn handle_fd(handle: Term) -> Option<i32> {
    let data = raw::efile(EFILE_RESOURCE_TYPE.load(Ordering::Acquire), handle)?;
    let guard = data
        .file
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    guard.as_ref().map(AsRawFd::as_raw_fd)
}

/// A NIF argument of the wrong type: the call raises `badarg` (enif_make_badarg).
#[derive(Debug, Clone, Copy)]
struct Badarg;

type Outcome = Result<O, Badarg>;

/// The result `value` as a term of `env`, built with the enif API.
fn make(env: *mut ErlNifEnv, value: &O) -> Term {
    match value {
        O::Atom(name) => arinsal_nif::enif_make_atom_len(env, name.as_ptr().cast(), name.len()),
        O::Int(n) => arinsal_nif::enif_make_int64(env, *n),
        O::BigInt(n) => match n.to_u64() {
            Some(n) => arinsal_nif::enif_make_uint64(env, n),
            None => arinsal_nif::enif_make_badarg(env),
        },
        O::Float(f) => arinsal_nif::enif_make_double(env, *f),
        O::Binary(bytes) => {
            raw::make_binary(env, bytes).unwrap_or_else(|| arinsal_nif::enif_make_badarg(env))
        }
        O::Tuple(items) => {
            let items = items.iter().map(|item| make(env, item)).collect::<Vec<_>>();
            arinsal_nif::enif_make_tuple_from_array(env, items.as_ptr(), items.len() as u32)
        }
        O::Nil => Term::NIL,
        O::List { elems, tail } if **tail == O::Nil => {
            let items = elems.iter().map(|item| make(env, item)).collect::<Vec<_>>();
            arinsal_nif::enif_make_list_from_array(env, items.as_ptr(), items.len() as u32)
        }
        _ => arinsal_nif::enif_make_badarg(env),
    }
}

/// Runs `op` on the decoded arguments and returns its result as a term of `env`.
fn call(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
    op: impl FnOnce(&[O]) -> Outcome,
) -> Term {
    let args = raw::args(argc, argv)
        .iter()
        .map(|arg| to_owned(*arg).map_err(|_| Badarg))
        .collect::<Result<Vec<_>, _>>();
    match args.and_then(|args| op(&args)) {
        Ok(result) => make(env, &result),
        Err(Badarg) => arinsal_nif::enif_make_badarg(env),
    }
}
fn atom(name: &str) -> O {
    O::atom(name)
}
fn pair(a: O, b: O) -> O {
    O::Tuple(vec![a, b])
}
fn ok() -> O {
    atom("ok")
}
fn success(value: O) -> O {
    pair(ok(), value)
}
fn error(name: &str) -> O {
    pair(atom("error"), atom(name))
}
fn invalid() -> O {
    error("einval")
}
fn number(value: &O) -> Option<i64> {
    match value {
        O::Int(n) => Some(*n),
        O::BigInt(n) => n.to_i64(),
        _ => None,
    }
}
fn numeric_i64(value: &O) -> Result<Option<i64>, Badarg> {
    if matches!(value, O::Int(_) | O::BigInt(_) | O::Float(_)) {
        Ok(number(value))
    } else {
        Err(Badarg)
    }
}
fn signed(value: &O) -> Result<i64, Badarg> {
    number(value).ok_or(Badarg)
}
fn u32_number(value: &O) -> Result<u32, Badarg> {
    signed(value)?.try_into().map_err(|_| Badarg)
}
fn i32_number(value: &O) -> Result<i32, Badarg> {
    signed(value)?.try_into().map_err(|_| Badarg)
}
fn integer(value: u64) -> O {
    i64::try_from(value)
        .map(O::Int)
        .unwrap_or_else(|_| O::BigInt(value.into()))
}
fn name(value: &O) -> Option<&str> {
    if let O::Atom(s) = value {
        Some(s)
    } else {
        None
    }
}
fn posix(err: &std::io::Error) -> O {
    posix_code(err.raw_os_error().unwrap_or(libc::EINVAL))
}
fn posix_code(code: i32) -> O {
    // Port of erts/emulator/beam/erl_errno_str.c:1229 (erl_errno_id), OTP-29.1.1.
    #[allow(clippy::match_overlapping_arm)]
    let name = match code {
        libc::EPERM => "eperm",
        libc::ENOENT => "enoent",
        libc::ESRCH => "esrch",
        libc::EINTR => "eintr",
        libc::EIO => "eio",
        libc::ENXIO => "enxio",
        libc::E2BIG => "e2big",
        libc::ENOEXEC => "enoexec",
        libc::EBADF => "ebadf",
        libc::ECHILD => "echild",
        libc::EDEADLK => "edeadlk",
        libc::ENOMEM => "enomem",
        libc::EACCES => "eacces",
        libc::EAGAIN => "eagain",
        libc::EFAULT => "efault",
        libc::EBUSY => "ebusy",
        libc::EEXIST => "eexist",
        libc::EXDEV => "exdev",
        libc::ENODEV => "enodev",
        libc::ENOTDIR => "enotdir",
        libc::EISDIR => "eisdir",
        libc::EINVAL => "einval",
        libc::ENFILE => "enfile",
        libc::EMFILE => "emfile",
        libc::ENOTTY => "enotty",
        libc::EFBIG => "efbig",
        libc::ENOSPC => "enospc",
        libc::ESPIPE => "espipe",
        libc::EROFS => "erofs",
        libc::EMLINK => "emlink",
        libc::EPIPE => "epipe",
        libc::EDOM => "edom",
        libc::ERANGE => "erange",
        libc::ENAMETOOLONG => "enametoolong",
        libc::ENOTEMPTY => "enotempty",
        libc::ELOOP => "eloop",
        libc::EOVERFLOW => "eoverflow",
        libc::ENOTSUP => "enotsup",
        // Same value as ENOTSUP on Linux, where erts compiles only the first case.
        #[allow(unreachable_patterns)]
        libc::EOPNOTSUPP => "eopnotsupp",
        libc::EILSEQ => "eilseq",
        libc::ETIMEDOUT => "etimedout",
        libc::ECANCELED => "ecanceled",
        _ => return error(&format!("errno_{code}")),
    };
    error(name)
}
fn path(value: &O) -> Result<PathBuf, O> {
    // Port of erts/emulator/nifs/unix/unix_prim_file.c:91 (efile_marshal_path), OTP-29.1.1.
    let O::Binary(bytes) = value else {
        return Err(invalid());
    };
    if bytes.is_empty() {
        return Err(invalid());
    }
    let end = bytes.iter().position(|&b| b == 0).ok_or_else(invalid)?;
    if bytes[end..].iter().any(|&b| b != 0) {
        return Err(invalid());
    }
    Ok(PathBuf::from(OsStr::from_bytes(&bytes[..end])))
}
fn path_result(value: &O) -> Result<PathBuf, O> {
    path(value)
}
/// The `efile` payload of the handle `term`; any other term is `badarg`.
fn efile<'a>(term: Term) -> Result<&'a raw::EfileData, Badarg> {
    raw::efile(EFILE_RESOURCE_TYPE.load(Ordering::Acquire), term).ok_or(Badarg)
}
/// Runs `op` on the open file of the handle `argv[0]`; a closed handle is `{error, einval}`.
// Port of erts/emulator/nifs/common/prim_file_nif.c:315-357 (file_handle_wrapper),
// OTP-29.1.1.
fn with_file(argv: *const Term, argc: c_int, op: impl FnOnce(&mut File) -> Outcome) -> Outcome {
    let handle = *raw::args(argc, argv).first().ok_or(Badarg)?;
    let data = efile(handle)?;
    let mut guard = data
        .file
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    match guard.as_mut() {
        Some(file) => op(file),
        None => Ok(invalid()),
    }
}
/// `{ok, Handle}` with a new `efile` resource owning `file`.
fn efile_term(env: *mut ErlNifEnv, file: File) -> Term {
    match raw::new_efile(env, EFILE_RESOURCE_TYPE.load(Ordering::Acquire), file) {
        Some(handle) => {
            let items = [make(env, &ok()), handle];
            arinsal_nif::enif_make_tuple_from_array(env, items.as_ptr(), 2)
        }
        None => make(env, &error("enomem")),
    }
}
/// Closes the file of the handle `argv[0]`.
// Port of erts/emulator/nifs/common/prim_file_nif.c:557-597 (close_nif_impl), OTP-29.1.1.
fn close_impl(argv: *const Term, argc: c_int) -> Outcome {
    let handle = *raw::args(argc, argv).first().ok_or(Badarg)?;
    let data = efile(handle)?;
    let file = data
        .file
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .take();
    match file {
        Some(file) => {
            drop(file);
            Ok(ok())
        }
        None => Ok(invalid()),
    }
}
fn read_full(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        match file.read(&mut buf[done..]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}
fn pread_full(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        match file.read_at(&mut buf[done..], offset + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}
/// Runs `op`, which opens a file or fails with an error term, and returns `{ok, Handle}`.
fn call_open(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
    op: impl FnOnce(&[O]) -> Result<Result<File, O>, Badarg>,
) -> Term {
    let args = raw::args(argc, argv)
        .iter()
        .map(|arg| to_owned(*arg).map_err(|_| Badarg))
        .collect::<Result<Vec<_>, _>>();
    match args.and_then(|args| op(&args)) {
        Ok(Ok(file)) => efile_term(env, file),
        Ok(Err(error)) => make(env, &error),
        Err(Badarg) => arinsal_nif::enif_make_badarg(env),
    }
}
extern "C" fn open_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call_open(env, argc, argv, |a| {
        let O::List { elems: modes, tail } = &a[1] else {
            if a[1] == O::Nil {
                return open_modes(&a[0], &[]);
            }
            return Err(Badarg);
        };
        let _ = tail;
        open_modes(&a[0], modes)
    })
}
fn open_modes(path_arg: &O, modes: &[O]) -> Result<Result<File, O>, Badarg> {
    // Port of erts/emulator/nifs/common/prim_file_nif.c:497 and
    // erts/emulator/nifs/unix/unix_prim_file.c:138 (get_flags), OTP-29.1.1.
    let mut r = false;
    let mut w = false;
    let mut append = false;
    let mut exclusive = false;
    let mut directory = false;
    let mut skip_type = false;
    let mut sync = false;
    for mode in modes {
        match name(mode) {
            Some("read") => r = true,
            Some("write") => w = true,
            Some("append") => append = true,
            Some("exclusive") => exclusive = true,
            Some("directory") => directory = true,
            Some("skip_type_check") => skip_type = true,
            Some("sync") => sync = true,
            _ => {}
        }
    }
    if append || exclusive {
        w = true;
    } else if !r && !w {
        r = true;
    }
    let path = match path_result(path_arg) {
        Ok(p) => p,
        Err(e) => return Ok(Err(e)),
    };
    let mut opts = OpenOptions::new();
    opts.read(r)
        .write(w)
        .append(append)
        .create(w)
        .truncate(w && !r && !append)
        .create_new(exclusive);
    opts.custom_flags(
        if directory { libc::O_DIRECTORY } else { 0 } | if sync { libc::O_SYNC } else { 0 },
    );
    match opts.open(&path) {
        Ok(file) => {
            if !directory && !skip_type && file.metadata().is_ok_and(|m| m.is_dir()) {
                return Ok(Err(error("eisdir")));
            }
            Ok(Ok(file))
        }
        Err(e) => Ok(Err(posix(&e))),
    }
}
extern "C" fn close_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |_| close_impl(argv, argc))
}
extern "C" fn delayed_close_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |_| close_impl(argv, argc))
}
extern "C" fn file_desc_to_ref_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call_open(env, argc, argv, |a| {
        let fd = i32_number(&a[0])?;
        // SAFETY: fcntl only reads the descriptor state and does not take ownership.
        if unsafe { libc::fcntl(fd, libc::F_GETFL) } < 0 {
            return Ok(Err(posix(&std::io::Error::last_os_error())));
        }
        // SAFETY: OTP transfers ownership of this existing file descriptor to the resource.
        Ok(Ok(unsafe { File::from_raw_fd(fd) }))
    })
}
extern "C" fn read_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        with_file(argv, argc, |file| {
            let Some(size) = numeric_i64(&a[1])? else {
                return Ok(invalid());
            };
            if size < 0 {
                return Ok(invalid());
            }
            let Ok(size) = usize::try_from(size) else {
                return Ok(error("enomem"));
            };
            let mut buf = Vec::new();
            if buf.try_reserve_exact(size).is_err() {
                return Ok(error("enomem"));
            }
            buf.resize(size, 0);
            match read_full(file, &mut buf) {
                Ok(0) => Ok(atom("eof")),
                Ok(n) => {
                    buf.truncate(n);
                    Ok(success(O::Binary(buf)))
                }
                Err(e) => Ok(posix(&e)),
            }
        })
    })
}
extern "C" fn pread_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        with_file(argv, argc, |file| {
            let (Some(offset), Some(size)) = (numeric_i64(&a[1])?, numeric_i64(&a[2])?) else {
                return Ok(invalid());
            };
            if offset < 0 || size < 0 {
                return Ok(invalid());
            }
            let Ok(size) = usize::try_from(size) else {
                return Ok(error("enomem"));
            };
            let mut buf = Vec::new();
            if buf.try_reserve_exact(size).is_err() {
                return Ok(error("enomem"));
            }
            buf.resize(size, 0);
            match pread_full(file, &mut buf, offset as u64) {
                Ok(0) => Ok(atom("eof")),
                Ok(n) => {
                    buf.truncate(n);
                    Ok(success(O::Binary(buf)))
                }
                Err(e) => Ok(posix(&e)),
            }
        })
    })
}
/// Runs `op` on the open file of the handle `argv[0]` and the raw arguments; a closed handle
/// is `{error, einval}`.
// Port of erts/emulator/nifs/common/prim_file_nif.c:315-357 (file_handle_wrapper),
// OTP-29.1.1.
fn with_file_term(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
    op: impl FnOnce(&mut File, &[Term]) -> Result<Term, Badarg>,
) -> Term {
    let args = raw::args(argc, argv);
    let result = args.first().ok_or(Badarg).and_then(|&handle| {
        let data = efile(handle)?;
        let mut guard = data
            .file
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match guard.as_mut() {
            Some(file) => op(file, args),
            None => Ok(make(env, &invalid())),
        }
    });
    result.unwrap_or_else(|Badarg| arinsal_nif::enif_make_badarg(env))
}
fn tuple_term(env: *mut ErlNifEnv, values: &[Term]) -> Term {
    arinsal_nif::enif_make_tuple_from_array(env, values.as_ptr(), values.len() as u32)
}
extern "C" fn write_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    // Port of erts/emulator/nifs/common/prim_file_nif.c:688-710 (write_nif_impl),
    // OTP-29.1.1: the iovec references the argument binaries; nothing is copied but
    // on-heap and unaligned binaries.
    with_file_term(env, argc, argv, |file, a| {
        let mut copy = Vec::new();
        let mut input = iovec::inspect_iovec(a[1], 64, &mut copy).ok_or(Badarg)?;
        Ok(match iovec::efile_writev(&*file, &mut input) {
            Err(code) => make(env, &posix_code(code)),
            Ok(_) if input.tail != Term::NIL => {
                tuple_term(env, &[make(env, &atom("continue")), input.tail])
            }
            Ok(_) => make(env, &ok()),
        })
    })
}
extern "C" fn pwrite_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    // Port of erts/emulator/nifs/common/prim_file_nif.c:752-780 (pwrite_nif_impl),
    // OTP-29.1.1.
    with_file_term(env, argc, argv, |file, a| {
        let offset = to_owned(a[1]).map_err(|_| Badarg)?;
        let offset = numeric_i64(&offset)?;
        let mut copy = Vec::new();
        let mut input = iovec::inspect_iovec(a[2], 64, &mut copy).ok_or(Badarg)?;
        let Some(offset) = offset.filter(|offset| *offset >= 0) else {
            return Ok(make(env, &invalid()));
        };
        Ok(
            match iovec::efile_pwritev(&*file, offset as u64, &mut input) {
                Err(code) => make(env, &posix_code(code)),
                Ok(bytes_written) if input.tail != Term::NIL => tuple_term(
                    env,
                    &[
                        make(env, &atom("continue")),
                        make(env, &integer(bytes_written)),
                        input.tail,
                    ],
                ),
                Ok(_) => make(env, &ok()),
            },
        )
    })
}
extern "C" fn seek_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        with_file(argv, argc, |file| {
            let offset = signed(&a[2])?;
            let from = match name(&a[1]) {
                Some("bof") if offset >= 0 => SeekFrom::Start(offset as u64),
                Some("bof") => return Ok(invalid()),
                Some("cur") => SeekFrom::Current(offset),
                Some("eof") => SeekFrom::End(offset),
                _ => return Err(Badarg),
            };
            Ok(file
                .seek(from)
                .map(|n| success(integer(n)))
                .unwrap_or_else(|e| posix(&e)))
        })
    })
}
extern "C" fn sync_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        with_file(argv, argc, |file| {
            let data_only = i32_number(&a[1])?;
            // Port of erts/emulator/nifs/unix/unix_prim_file.c (efile_sync), OTP-29.1.1.
            #[cfg(target_vendor = "apple")]
            let _ = data_only;
            #[cfg(target_vendor = "apple")]
            let result = nix::fcntl::fcntl(file.as_raw_fd(), nix::fcntl::FcntlArg::F_BARRIERFSYNC)
                .map(|_| ())
                .map_err(|error| std::io::Error::from_raw_os_error(error as i32));
            #[cfg(not(target_vendor = "apple"))]
            let result = if data_only == 0 {
                file.sync_all()
            } else {
                file.sync_data()
            };
            Ok(result.map(|()| ok()).unwrap_or_else(|e| posix(&e)))
        })
    })
}
extern "C" fn truncate_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |_| {
        with_file(argv, argc, |file| {
            let position = match file.stream_position() {
                Ok(p) => p,
                Err(e) => return Ok(posix(&e)),
            };
            Ok(file
                .set_len(position)
                .map(|()| ok())
                .unwrap_or_else(|e| posix(&e)))
        })
    })
}
extern "C" fn advise_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        with_file(argv, argc, |_file| {
            let (Some(offset), Some(length)) = (numeric_i64(&a[1])?, numeric_i64(&a[2])?) else {
                return Ok(invalid());
            };
            if offset < 0 || length < 0 {
                return Ok(invalid());
            }
            #[cfg(target_os = "linux")]
            let advice = match name(&a[3]) {
                Some("normal") => rustix::fs::Advice::Normal,
                Some("random") => rustix::fs::Advice::Random,
                Some("sequential") => rustix::fs::Advice::Sequential,
                Some("will_need") => rustix::fs::Advice::WillNeed,
                Some("dont_need") => rustix::fs::Advice::DontNeed,
                Some("no_reuse") => rustix::fs::Advice::NoReuse,
                _ => return Ok(invalid()),
            };
            #[cfg(not(target_os = "linux"))]
            if !matches!(
                name(&a[3]),
                Some("normal" | "random" | "sequential" | "will_need" | "dont_need" | "no_reuse")
            ) {
                return Ok(invalid());
            }
            // Port of erts/emulator/nifs/unix/unix_prim_file.c (efile_advise), OTP-29.1.1.
            // Without POSIX_FADVISE (macOS) OTP treats advice as successful.
            #[cfg(target_os = "linux")]
            {
                // A zero length means "to the end of the file" for posix_fadvise.
                let len = std::num::NonZeroU64::new(length as u64);
                if let Err(errno) = rustix::fs::fadvise(&*_file, offset as u64, len, advice) {
                    return Ok(posix(&std::io::Error::from(errno)));
                }
            }
            Ok(ok())
        })
    })
}
extern "C" fn allocate_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        with_file(argv, argc, |file| {
            let (Some(offset), Some(length)) = (numeric_i64(&a[1])?, numeric_i64(&a[2])?) else {
                return Ok(invalid());
            };
            let Some(end) = offset
                .checked_add(length)
                .filter(|_| offset >= 0 && length >= 0)
            else {
                return Ok(invalid());
            };
            // Port of erts/emulator/nifs/unix/unix_prim_file.c (efile_allocate), OTP-29.1.1.
            #[cfg(target_os = "linux")]
            {
                let _ = end;
                loop {
                    match rustix::fs::fallocate(
                        &*file,
                        rustix::fs::FallocateFlags::empty(),
                        offset as u64,
                        length as u64,
                    ) {
                        Err(rustix::io::Errno::INTR) => continue,
                        // The posix_fallocate fallback of erts; glibc emulates by writing
                        // blocks, which for a plain size extension is `set_len`.
                        Err(rustix::io::Errno::OPNOTSUPP) => {
                            let old = match file.metadata() {
                                Ok(m) => m.len(),
                                Err(e) => return Ok(posix(&e)),
                            };
                            if end as u64 > old
                                && let Err(e) = file.set_len(end as u64)
                            {
                                return Ok(posix(&e));
                            }
                            break;
                        }
                        Err(errno) => return Ok(posix(&std::io::Error::from(errno))),
                        Ok(()) => break,
                    }
                }
                Ok(ok())
            }
            #[cfg(not(target_os = "linux"))]
            {
                let old = match file.metadata() {
                    Ok(m) => m.len(),
                    Err(e) => return Ok(posix(&e)),
                };
                if end as u64 <= old {
                    return Ok(ok());
                }
                let mut request = libc::fstore_t {
                    fst_flags: libc::F_ALLOCATECONTIG,
                    fst_posmode: libc::F_PEOFPOSMODE,
                    fst_offset: 0,
                    fst_length: end - old as i64,
                    fst_bytesalloc: 0,
                };
                // SAFETY: request is initialized and file owns a valid descriptor.
                let mut ret =
                    unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &mut request) };
                if ret < 0 {
                    request.fst_flags = libc::F_ALLOCATEALL;
                    // SAFETY: request remains initialized and file owns the descriptor.
                    ret =
                        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &mut request) };
                }
                if ret < 0 {
                    return Ok(posix(&std::io::Error::last_os_error()));
                }
                Ok(file
                    .set_len(end as u64)
                    .map(|()| ok())
                    .unwrap_or_else(|e| posix(&e)))
            }
        })
    })
}
extern "C" fn get_handle_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |_| {
        with_file(argv, argc, |file| {
            Ok(O::Binary(file.as_raw_fd().to_ne_bytes().to_vec()))
        })
    })
}
extern "C" fn ipread_s32bu_p32bu_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        with_file(argv, argc, |file| {
            let (Some(offset), Some(max)) = (numeric_i64(&a[1])?, numeric_i64(&a[2])?) else {
                return Ok(invalid());
            };
            if offset < 0 || max >= 1_i64 << 31 {
                return Ok(invalid());
            }
            let mut pointer = [0; 8];
            match pread_full(file, &mut pointer, offset as u64) {
                Ok(8) => {}
                Ok(_) => return Ok(atom("eof")),
                Err(e) => return Ok(posix(&e)),
            }
            let size = u32::from_be_bytes(pointer[..4].try_into().unwrap());
            let target = u32::from_be_bytes(pointer[4..].try_into().unwrap());
            if i64::from(size) > max {
                return Ok(atom("eof"));
            }
            let mut data = Vec::new();
            if data.try_reserve_exact(size as usize).is_err() {
                return Ok(error("enomem"));
            }
            data.resize(size as usize, 0);
            let payload = match pread_full(file, &mut data, u64::from(target)) {
                Ok(0) => atom("eof"),
                Ok(n) => {
                    data.truncate(n);
                    O::Binary(data)
                }
                Err(e) => return Ok(posix(&e)),
            };
            Ok(success(O::Tuple(vec![
                O::Int(i64::from(size)),
                O::Int(i64::from(target)),
                payload,
            ])))
        })
    })
}
// mode_t is u16 on macOS and u32 on Linux, hence the conversions.
#[allow(clippy::useless_conversion)]
fn file_info(meta: &fs::Metadata, access: &str) -> O {
    // Port of erts/emulator/nifs/common/prim_file_nif.c:996 (build_file_info) and
    // erts/emulator/nifs/unix/unix_prim_file.c:699 (build_file_info), OTP-29.1.1.
    let kind = meta.file_type();
    let file_type = if kind.is_dir() {
        "directory"
    } else if kind.is_file() {
        "regular"
    } else if kind.is_symlink() {
        "symlink"
    } else if meta.mode() & u32::from(libc::S_IFMT) == u32::from(libc::S_IFCHR)
        || meta.mode() & u32::from(libc::S_IFMT) == u32::from(libc::S_IFBLK)
    {
        "device"
    } else {
        "other"
    };
    O::Tuple(vec![
        atom("file_info"),
        integer(meta.len()),
        atom(file_type),
        atom(access),
        O::Int(meta.atime().clamp(-2_145_916_800, 253_402_300_799)),
        O::Int(meta.mtime().clamp(-2_145_916_800, 253_402_300_799)),
        O::Int(meta.ctime().clamp(-2_145_916_800, 253_402_300_799)),
        integer(u64::from(meta.mode())),
        integer(meta.nlink()),
        integer(meta.dev() as u32 as u64),
        integer(meta.rdev() as u32 as u64),
        integer(meta.ino() as u32 as u64),
        integer(u64::from(meta.uid())),
        integer(u64::from(meta.gid())),
    ])
}
fn path_access(path: &Path) -> String {
    let read = rustix::fs::access(path, rustix::fs::Access::READ_OK).is_ok();
    let write = rustix::fs::access(path, rustix::fs::Access::WRITE_OK).is_ok();
    match (read, write) {
        (true, true) => "read_write",
        (true, false) => "read",
        (false, true) => "write",
        _ => "none",
    }
    .into()
}
fn handle_access(meta: &fs::Metadata) -> &'static str {
    let mode = meta.mode();
    // SAFETY: geteuid/getegid are side-effect-free process credential queries.
    let uid = unsafe { libc::geteuid() };
    // SAFETY: getegid is a side-effect-free process credential query.
    let gid = unsafe { libc::getegid() };
    let bits = if uid == meta.uid() {
        (mode >> 6) & 7
    } else if gid == meta.gid() {
        (mode >> 3) & 7
    } else {
        mode & 7
    };
    match (bits & 4 != 0, bits & 2 != 0) {
        (true, true) => "read_write",
        (true, false) => "read",
        (false, true) => "write",
        _ => "none",
    }
}
extern "C" fn read_info_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        let follow = i32_number(&a[1])? != 0;
        let path = match path_result(&a[0]) {
            Ok(p) => p,
            Err(e) => return Ok(e),
        };
        let meta = if follow {
            fs::metadata(&path)
        } else {
            fs::symlink_metadata(&path)
        };
        Ok(meta
            .map(|m| file_info(&m, &path_access(&path)))
            .unwrap_or_else(|e| posix(&e)))
    })
}
extern "C" fn read_handle_info_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |_| {
        with_file(argv, argc, |file| {
            Ok(file
                .metadata()
                .map(|m| {
                    let access = handle_access(&m);
                    file_info(&m, access)
                })
                .unwrap_or_else(|e| posix(&e)))
        })
    })
}
extern "C" fn read_file_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        let path = match path_result(&a[0]) {
            Ok(p) => p,
            Err(e) => return Ok(e),
        };
        if fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
            return Ok(error("eisdir"));
        }
        Ok(fs::read(path)
            .map(|data| success(O::Binary(data)))
            .unwrap_or_else(|e| posix(&e)))
    })
}
// Port of erts/emulator/nifs/common/prim_file_nif.c:1132 (list_dir_nif) and
// erts/emulator/nifs/unix/unix_prim_file.c:907 (efile_list_dir), OTP-29.1.1.
extern "C" fn list_dir_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let Ok(path_arg) = to_owned(raw::args(argc, argv)[0]) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let path = match path_result(&path_arg) {
        Ok(path) => path,
        Err(error) => return make(env, &error),
    };
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) => return make(env, &posix(&error)),
    };
    let mut names = Term::NIL;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => return make(env, &posix(&error)),
        };
        let Some(name) = raw::make_binary(env, entry.file_name().as_bytes()) else {
            return arinsal_nif::enif_make_badarg(env);
        };
        names = arinsal_nif::enif_make_list_cell(env, name, names);
    }
    let result = [Term::atom(arinsal_term::atoms::OK), names];
    arinsal_nif::enif_make_tuple_from_array(env, result.as_ptr(), 2)
}
extern "C" fn read_link_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        let path = match path_result(&a[0]) {
            Ok(p) => p,
            Err(e) => return Ok(e),
        };
        Ok(fs::read_link(path)
            .map(|target| success(O::Binary(target.into_os_string().into_vec())))
            .unwrap_or_else(|e| posix(&e)))
    })
}
fn unary_path(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
    op: impl FnOnce(PathBuf) -> std::io::Result<()>,
) -> Term {
    call(env, argc, argv, |a| {
        let path = match path_result(&a[0]) {
            Ok(p) => p,
            Err(e) => return Ok(e),
        };
        Ok(op(path).map(|()| ok()).unwrap_or_else(|e| posix(&e)))
    })
}
fn binary_path(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
    op: impl FnOnce(PathBuf, PathBuf) -> std::io::Result<()>,
) -> Term {
    call(env, argc, argv, |a| {
        let first = match path_result(&a[0]) {
            Ok(p) => p,
            Err(e) => return Ok(e),
        };
        let second = match path_result(&a[1]) {
            Ok(p) => p,
            Err(e) => return Ok(e),
        };
        Ok(op(first, second)
            .map(|()| ok())
            .unwrap_or_else(|e| posix(&e)))
    })
}
extern "C" fn make_dir_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    unary_path(env, argc, argv, fs::create_dir)
}
extern "C" fn del_file_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    unary_path(env, argc, argv, fs::remove_file)
}
extern "C" fn del_dir_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    // Port of erts/emulator/nifs/unix/unix_prim_file.c (efile_del_dir), OTP-29.1.1.
    call(env, argc, argv, |a| {
        let path = match path_result(&a[0]) {
            Ok(path) => path,
            Err(error) => return Ok(error),
        };
        match fs::remove_dir(&path) {
            Ok(()) => Ok(ok()),
            Err(error) => {
                let mut code = error.raw_os_error().unwrap_or(libc::EINVAL);
                if code == libc::ENOTEMPTY {
                    code = libc::EEXIST;
                }
                if code == libc::EEXIST
                    && let (Ok(path_stat), Ok(cwd_stat)) = (fs::metadata(&path), fs::metadata("."))
                    && path_stat.dev() == cwd_stat.dev()
                    && path_stat.ino() == cwd_stat.ino()
                {
                    code = libc::EINVAL;
                }
                Ok(posix_code(code))
            }
        }
    })
}
extern "C" fn rename_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    // Port of erts/emulator/nifs/unix/unix_prim_file.c (efile_rename), OTP-29.1.1.
    call(env, argc, argv, |a| {
        let old_path = match path_result(&a[0]) {
            Ok(path) => path,
            Err(error) => return Ok(error),
        };
        let new_path = match path_result(&a[1]) {
            Ok(path) => path,
            Err(error) => return Ok(error),
        };
        match fs::rename(&old_path, &new_path) {
            Ok(()) => Ok(ok()),
            Err(error) => {
                let mut code = error.raw_os_error().unwrap_or(libc::EINVAL);
                if code == libc::ENOTEMPTY {
                    code = libc::EEXIST;
                }
                if old_path.as_os_str().as_bytes() == b"/" {
                    code = libc::EINVAL;
                }
                Ok(posix_code(code))
            }
        }
    })
}
extern "C" fn make_hard_link_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    binary_path(env, argc, argv, fs::hard_link)
}
extern "C" fn make_soft_link_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    binary_path(env, argc, argv, std::os::unix::fs::symlink)
}
extern "C" fn get_cwd_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |_| {
        Ok(std::env::current_dir()
            .map(|p| success(O::Binary(p.into_os_string().into_vec())))
            .unwrap_or_else(|e| posix(&e)))
    })
}
extern "C" fn set_cwd_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    unary_path(env, argc, argv, std::env::set_current_dir)
}
extern "C" fn get_device_cwd_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        i32_number(&a[0])?;
        Ok(error("enotsup"))
    })
}
extern "C" fn altname_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| match path_result(&a[0]) {
        Ok(_) => Ok(error("enotsup")),
        Err(e) => Ok(e),
    })
}
extern "C" fn set_permissions_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        let mode = u32_number(&a[1])? & 0o7777;
        let path = match path_result(&a[0]) {
            Ok(p) => p,
            Err(e) => return Ok(e),
        };
        // Port of erts/emulator/nifs/unix/unix_prim_file.c:819
        // (efile_set_permissions), OTP-29.1.1.
        let result = fs::set_permissions(&path, fs::Permissions::from_mode(mode))
            .or_else(|_| fs::set_permissions(&path, fs::Permissions::from_mode(mode & !0o6000)));
        Ok(result.map(|()| ok()).unwrap_or_else(|e| posix(&e)))
    })
}
extern "C" fn set_owner_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        let uid = i32_number(&a[1])?;
        let gid = i32_number(&a[2])?;
        let path = match path_result(&a[0]) {
            Ok(p) => p,
            Err(e) => return Ok(e),
        };
        // chown(2) with the raw ids; -1 leaves an id unchanged.
        let owner = (uid != -1).then(|| rustix::fs::Uid::from_raw_unchecked(uid as u32));
        let group = (gid != -1).then(|| rustix::fs::Gid::from_raw_unchecked(gid as u32));
        Ok(rustix::fs::chown(&path, owner, group)
            .map(|()| ok())
            .unwrap_or_else(|e| posix(&e.into())))
    })
}
extern "C" fn set_time_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        let atime = signed(&a[1])?;
        let mtime = signed(&a[2])?;
        let _ctime = signed(&a[3])?;
        let path = match path_result(&a[0]) {
            Ok(p) => p,
            Err(e) => return Ok(e),
        };
        // Port of erts/emulator/nifs/unix/unix_prim_file.c:844 (efile_set_time), OTP-29.1.1.
        // utimensat updates metadata without opening the file, as utime does in erts.
        let times = rustix::fs::Timestamps {
            last_access: rustix::fs::Timespec {
                tv_sec: atime,
                tv_nsec: 0,
            },
            last_modification: rustix::fs::Timespec {
                tv_sec: mtime,
                tv_nsec: 0,
            },
        };
        Ok(
            rustix::fs::utimensat(rustix::fs::CWD, &path, &times, rustix::fs::AtFlags::empty())
                .map(|()| ok())
                .unwrap_or_else(|e| posix(&e.into())),
        )
    })
}
