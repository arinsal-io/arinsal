//! The `prim_file` NIFs: the function table, load/upgrade, the `efile` resource state
//! machine and the `*_nif` wrappers over the `efile_*` layer.
// Port of erts/emulator/nifs/common/prim_file_nif.c and prim_file_nif.h, OTP-29.1.1.

use std::ffi::{CStr, c_int, c_void};
use std::io::IoSliceMut;
use std::sync::atomic::{AtomicPtr, Ordering};

use arinsal_nif::{
    ERL_NIF_DIRTY_JOB_IO_BOUND, ErlNifBinary, ErlNifEntry, ErlNifEnv, ErlNifFunc,
    ErlNifResourceTypeInit,
};
use arinsal_term::Term;

use crate::raw::{self, Efile, StaticTerm};
use crate::unix_prim_file::{
    efile_advise, efile_allocate, efile_altname, efile_close, efile_del_dir, efile_del_file,
    efile_dup_handle, efile_from_fd, efile_get_cwd, efile_get_device_cwd, efile_get_handle,
    efile_list_dir, efile_make_dir, efile_make_hard_link, efile_make_soft_link, efile_marshal_path,
    efile_open, efile_preadv, efile_pwritev, efile_read_handle_info, efile_read_info,
    efile_read_link, efile_readv, efile_rename, efile_seek, efile_set_cwd, efile_set_owner,
    efile_set_permissions, efile_set_time, efile_sync, efile_truncate, efile_writev,
};

/// `posix_errno_t`.
pub(crate) type PosixErrno = c_int;

// enum efile_modes_t (prim_file_nif.h).
pub(crate) const EFILE_MODE_READ: u32 = 1 << 0;
/// Implies truncating file when used alone.
pub(crate) const EFILE_MODE_WRITE: u32 = 1 << 1;
pub(crate) const EFILE_MODE_APPEND: u32 = 1 << 2;
pub(crate) const EFILE_MODE_EXCLUSIVE: u32 = 1 << 3;
pub(crate) const EFILE_MODE_SYNC: u32 = 1 << 4;
/// Special for device files on Unix.
pub(crate) const EFILE_MODE_SKIP_TYPE_CHECK: u32 = 1 << 5;
pub(crate) const EFILE_MODE_DIRECTORY: u32 = 1 << 7;
pub(crate) const EFILE_MODE_FROM_ALREADY_OPEN_FD: u32 = 1 << 8;
pub(crate) const EFILE_MODE_READ_WRITE: u32 = EFILE_MODE_READ | EFILE_MODE_WRITE;

// enum efile_access_t (prim_file_nif.h).
pub(crate) const EFILE_ACCESS_NONE: u32 = 0;
pub(crate) const EFILE_ACCESS_READ: u32 = 1;
pub(crate) const EFILE_ACCESS_WRITE: u32 = 2;
pub(crate) const EFILE_ACCESS_READ_WRITE: u32 = EFILE_ACCESS_READ | EFILE_ACCESS_WRITE;

/// `enum efile_seek_t`.
#[derive(Clone, Copy)]
pub(crate) enum EfileSeek {
    Bof,
    Cur,
    Eof,
}

// enum efile_filetype_t (prim_file_nif.h).
pub(crate) const EFILE_FILETYPE_DEVICE: u32 = 0;
pub(crate) const EFILE_FILETYPE_DIRECTORY: u32 = 1;
pub(crate) const EFILE_FILETYPE_REGULAR: u32 = 2;
pub(crate) const EFILE_FILETYPE_SYMLINK: u32 = 3;
pub(crate) const EFILE_FILETYPE_OTHER: u32 = 4;

/// `enum efile_advise_t`.
#[derive(Clone, Copy)]
pub(crate) enum EfileAdvise {
    Normal,
    Random,
    Sequential,
    WillNeed,
    DontNeed,
    NoReuse,
}

// enum efile_state_t (prim_file_nif.h).
pub(crate) const EFILE_STATE_IDLE: u32 = 0;
pub(crate) const EFILE_STATE_BUSY: u32 = 1;
pub(crate) const EFILE_STATE_CLOSE_PENDING: u32 = 2;
pub(crate) const EFILE_STATE_CLOSED: u32 = 3;

/// `efile_fileinfo_t`.
// Port of erts/emulator/nifs/common/prim_file_nif.h (efile_fileinfo_t), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct EfileFileinfo {
    pub(crate) size: i64,
    pub(crate) r#type: u32,
    pub(crate) access: u32,
    pub(crate) mode: u32,
    pub(crate) links: u32,
    pub(crate) major_device: u32,
    pub(crate) minor_device: u32,
    pub(crate) inode: u32,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) a_time: i64,
    pub(crate) m_time: i64,
    pub(crate) c_time: i64,
}

/// prim_file_nif.h: `EFILE_MIN_FILETIME` / `EFILE_MAX_FILETIME`.
const EFILE_MIN_FILETIME: i64 = -2145916800;
const EFILE_MAX_FILETIME: i64 = 253402300799;

/// `efile_resource_type`.
static EFILE_RESOURCE_TYPE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

fn efile_resource_type() -> *mut c_void {
    EFILE_RESOURCE_TYPE.load(Ordering::Relaxed)
}

static AM_CLOSE: StaticTerm = StaticTerm::new();
static AM_OK: StaticTerm = StaticTerm::new();
static AM_ERROR: StaticTerm = StaticTerm::new();
static AM_CONTINUE: StaticTerm = StaticTerm::new();
static AM_FILE_INFO: StaticTerm = StaticTerm::new();
// File modes
static AM_READ: StaticTerm = StaticTerm::new();
static AM_WRITE: StaticTerm = StaticTerm::new();
static AM_EXCLUSIVE: StaticTerm = StaticTerm::new();
static AM_APPEND: StaticTerm = StaticTerm::new();
static AM_SYNC: StaticTerm = StaticTerm::new();
static AM_SKIP_TYPE_CHECK: StaticTerm = StaticTerm::new();
// enum efile_access_t; read and write are defined above.
static AM_READ_WRITE: StaticTerm = StaticTerm::new();
static AM_NONE: StaticTerm = StaticTerm::new();
// enum efile_advise_t
static AM_NORMAL: StaticTerm = StaticTerm::new();
static AM_RANDOM: StaticTerm = StaticTerm::new();
static AM_SEQUENTIAL: StaticTerm = StaticTerm::new();
static AM_WILL_NEED: StaticTerm = StaticTerm::new();
static AM_DONT_NEED: StaticTerm = StaticTerm::new();
static AM_NO_REUSE: StaticTerm = StaticTerm::new();
// enum efile_filetype_t
static AM_DEVICE: StaticTerm = StaticTerm::new();
static AM_DIRECTORY: StaticTerm = StaticTerm::new();
static AM_REGULAR: StaticTerm = StaticTerm::new();
static AM_SYMLINK: StaticTerm = StaticTerm::new();
static AM_OTHER: StaticTerm = StaticTerm::new();
// enum efile_seek_t, 'eof' marker.
static AM_BOF: StaticTerm = StaticTerm::new();
static AM_CUR: StaticTerm = StaticTerm::new();
static AM_EOF: StaticTerm = StaticTerm::new();

/// `erts_prim_file_pid`.
static ERTS_PRIM_FILE_PID: StaticTerm = StaticTerm::new();

const IO: u32 = ERL_NIF_DIRTY_JOB_IO_BOUND;

type FileOpImpl = fn(Efile, *mut ErlNifEnv, &[Term]) -> Term;

/// `WRAP_FILE_HANDLE_EXPORT(name)`: `name` runs `name_impl` through `file_handle_wrapper`.
macro_rules! wrap_file_handle_export {
    ($($name:ident => $impl:ident),* $(,)?) => {$(
        extern "C" fn $name(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
            file_handle_wrapper($impl, env, raw::args(argc, argv))
        }
    )*};
}

wrap_file_handle_export! {
    read_nif => read_nif_impl,
    write_nif => write_nif_impl,
    pread_nif => pread_nif_impl,
    pwrite_nif => pwrite_nif_impl,
    seek_nif => seek_nif_impl,
    sync_nif => sync_nif_impl,
    truncate_nif => truncate_nif_impl,
    allocate_nif => allocate_nif_impl,
    advise_nif => advise_nif_impl,
    get_handle_nif => get_handle_nif_impl,
    ipread_s32bu_p32bu_nif => ipread_s32bu_p32bu_nif_impl,
    read_handle_info_nif => read_handle_info_nif_impl,
}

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
    // These operations are equivalent to chained calls of other operations, but have been
    // moved down to avoid excessive rescheduling.
    ErlNifFunc::new(c"ipread_s32bu_p32bu_nif", 3, ipread_s32bu_p32bu_nif, IO),
    ErlNifFunc::new(c"read_file_nif", 1, read_file_nif, IO),
    // Internal ops.
    ErlNifFunc::new(c"get_handle_nif", 1, get_handle_nif, 0),
    ErlNifFunc::new(c"delayed_close_nif", 1, delayed_close_nif, IO),
    ErlNifFunc::new(c"altname_nif", 1, altname_nif, IO),
    ErlNifFunc::new(c"file_desc_to_ref_nif", 1, file_desc_to_ref_nif, IO),
];

/// `ERL_NIF_INIT(prim_file, nif_funcs, load, NULL, upgrade, unload)`.
// Port of erts/emulator/nifs/common/prim_file_nif.c:221 (ERL_NIF_INIT), OTP-29.1.1.
pub(crate) static ENTRY: ErlNifEntry = ErlNifEntry::new(
    c"prim_file",
    &NIF_FUNCS,
    Some(load),
    Some(upgrade),
    Some(unload),
);

const LOAD_ATOMS: [(&CStr, &StaticTerm); 28] = [
    (c"close", &AM_CLOSE),
    (c"ok", &AM_OK),
    (c"error", &AM_ERROR),
    (c"continue", &AM_CONTINUE),
    (c"read", &AM_READ),
    (c"write", &AM_WRITE),
    (c"exclusive", &AM_EXCLUSIVE),
    (c"append", &AM_APPEND),
    (c"sync", &AM_SYNC),
    (c"skip_type_check", &AM_SKIP_TYPE_CHECK),
    (c"directory", &AM_DIRECTORY),
    (c"read_write", &AM_READ_WRITE),
    (c"none", &AM_NONE),
    (c"normal", &AM_NORMAL),
    (c"random", &AM_RANDOM),
    (c"sequential", &AM_SEQUENTIAL),
    (c"will_need", &AM_WILL_NEED),
    (c"dont_need", &AM_DONT_NEED),
    (c"no_reuse", &AM_NO_REUSE),
    (c"device", &AM_DEVICE),
    (c"directory", &AM_DIRECTORY),
    (c"regular", &AM_REGULAR),
    (c"symlink", &AM_SYMLINK),
    (c"other", &AM_OTHER),
    (c"file_info", &AM_FILE_INFO),
    (c"bof", &AM_BOF),
    (c"cur", &AM_CUR),
    (c"eof", &AM_EOF),
];

/// `load`: `load_info` is the pid of `erts_prim_file`, which closes orphaned files.
// Port of erts/emulator/nifs/common/prim_file_nif.c:229-285 (load), OTP-29.1.1.
extern "C" fn load(env: *mut ErlNifEnv, priv_data: *mut *mut c_void, prim_file_pid: Term) -> c_int {
    let mut pid = Term::NIL;
    if arinsal_nif::enif_get_local_pid(env, prim_file_pid, &mut pid) == 0 {
        debug_assert!(false, "bad pid passed to prim_file_nif");
    }
    ERTS_PRIM_FILE_PID.set(pid);
    for (name, slot) in LOAD_ATOMS {
        slot.set(arinsal_nif::enif_make_atom(env, name.as_ptr()));
    }
    let callbacks = ErlNifResourceTypeInit {
        down: Some(owner_death_callback),
        dtor: None,
        stop: None,
        dyncall: Some(dyncall),
        members: 4,
    };
    let kind = arinsal_nif::enif_init_resource_type(
        env,
        c"efile".as_ptr(),
        &callbacks,
        1, // ERL_NIF_RT_CREATE
        std::ptr::null_mut(),
    );
    EFILE_RESOURCE_TYPE.store(kind, Ordering::Relaxed);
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
    if !raw::get_priv(old_priv_data).is_null() {
        return -1; // Don't know how to do that
    }
    if !raw::get_priv(priv_data).is_null() {
        return -1; // Don't know how to do that
    }
    if load(env, priv_data, load_info) != 0 {
        return -1;
    }
    0
}

fn tuple(env: *mut ErlNifEnv, items: &[Term]) -> Term {
    arinsal_nif::enif_make_tuple_from_array(env, items.as_ptr(), items.len() as u32)
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:308-311 (posix_error_to_tuple),
// OTP-29.1.1.
fn posix_error_to_tuple(env: *mut ErlNifEnv, posix_errno: PosixErrno) -> Term {
    let name = arinsal_drv::errno_id(posix_errno);
    let error = arinsal_nif::enif_make_atom_len(env, name.as_ptr().cast(), name.len());
    tuple(env, &[AM_ERROR.get(), error])
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:313-315 (get_file_data), OTP-29.1.1.
fn get_file_data(env: *mut ErlNifEnv, opaque: Term) -> Option<Efile> {
    raw::get_file_data(env, opaque, efile_resource_type())
}

// Port of the erts_atomic32_cmpxchg_* operations used by prim_file_nif.c, OTP-29.1.1.
fn cmpxchg(d: Efile, new: u32, expected: u32, success: Ordering) -> u32 {
    let failure = if success == Ordering::Acquire {
        Ordering::Acquire
    } else {
        Ordering::Relaxed
    };
    match d
        .common
        .state
        .compare_exchange(expected, new, success, failure)
    {
        Ok(previous) | Err(previous) => previous,
    }
}

/// All file handle operations are passed through a wrapper that handles state
/// transitions, marking it as busy during the course of the operation, and closing on
/// completion if the owner died in the middle of an operation.
///
/// IDLE -> BUSY (file_handle_wrapper | dyncall_dup) | CLOSED (owner_death_callback);
/// BUSY -> IDLE (file_handle_wrapper | dyncall_dup) | CLOSED (close_nif_impl) |
/// CLOSE_PENDING (owner_death_callback); CLOSE_PENDING -> CLOSED (file_handle_wrapper |
/// dyncall_dup).
// Port of erts/emulator/nifs/common/prim_file_nif.c:317-351 (file_handle_wrapper),
// OTP-29.1.1.
fn file_handle_wrapper(operation: FileOpImpl, env: *mut ErlNifEnv, argv: &[Term]) -> Term {
    let Some(d) = argv.first().and_then(|&opaque| get_file_data(env, opaque)) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let mut previous_state = cmpxchg(d, EFILE_STATE_BUSY, EFILE_STATE_IDLE, Ordering::Acquire);
    if previous_state == EFILE_STATE_IDLE {
        let result = operation(d, env, &argv[1..]);
        previous_state = cmpxchg(d, EFILE_STATE_IDLE, EFILE_STATE_BUSY, Ordering::Release);
        debug_assert_ne!(previous_state, EFILE_STATE_IDLE);
        if previous_state == EFILE_STATE_CLOSE_PENDING {
            // Here and in dyncall_dup are the only points where a change from
            // CLOSE_PENDING is possible, and we're running synchronously, so we can't race
            // with anything else here.
            let mut ignored = 0;
            d.common.state.store(EFILE_STATE_CLOSED, Ordering::Release);
            efile_close(d, &mut ignored);
        }
        result
    } else {
        // CLOSE_PENDING should be impossible at this point since it requires a transition
        // from BUSY; the only valid state here is CLOSED.
        debug_assert_eq!(previous_state, EFILE_STATE_CLOSED);
        posix_error_to_tuple(env, libc::EINVAL)
    }
}

/// This is a special close operation used by the erts_prim_file process for cleaning up
/// orphaned files. It differs from the ordinary close_nif in that it only works for files
/// that have already entered the CLOSED state.
// Port of erts/emulator/nifs/common/prim_file_nif.c:353-371 (delayed_close_nif),
// OTP-29.1.1.
extern "C" fn delayed_close_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 1);
    let Some(d) = get_file_data(env, argv[0]) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    debug_assert_eq!(d.common.state.load(Ordering::Acquire), EFILE_STATE_CLOSED);
    let mut ignored = 0;
    efile_close(d, &mut ignored);
    AM_OK.get()
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:373-419 (owner_death_callback),
// OTP-29.1.1.
extern "C" fn owner_death_callback(
    env: *mut ErlNifEnv,
    obj: *mut c_void,
    _pid: *mut c_void,
    _mon: *mut c_void,
) {
    let d = raw::callback_object(obj);
    loop {
        let previous_state = cmpxchg(d, EFILE_STATE_CLOSED, EFILE_STATE_IDLE, Ordering::Acquire);
        match previous_state {
            EFILE_STATE_IDLE => {
                // We cannot close the file here as that could block a normal scheduler, so
                // we tell erts_prim_file to do it for us.
                //
                // This can in turn become a bottleneck (especially in cases like NFS
                // failure), but it's less problematic than blocking thread progress.
                let file_ref = raw::make_resource(env, d);
                let message = tuple(env, &[AM_CLOSE.get(), file_ref]);
                if !raw::enif_send(
                    env,
                    &ERTS_PRIM_FILE_PID.get(),
                    std::ptr::null_mut(),
                    message,
                ) {
                    panic!("Failed to defer prim_file close.");
                }
                return;
            }
            // We're either already closed or managed to mark ourselves for closure in the
            // previous iteration.
            EFILE_STATE_CLOSE_PENDING | EFILE_STATE_CLOSED => return,
            _ => {
                // BUSY: schedule ourselves to be closed once the current operation
                // finishes, retrying the [IDLE -> CLOSED] transition in case we narrowly
                // passed the [BUSY -> IDLE] one.
                cmpxchg(
                    d,
                    EFILE_STATE_CLOSE_PENDING,
                    EFILE_STATE_BUSY,
                    Ordering::Relaxed,
                );
            }
        }
    }
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:421-447 (dyncall_dup), OTP-29.1.1.
fn dyncall_dup(env: *mut ErlNifEnv, d: Efile, dc_dup: &mut raw::PrimFileNifDyncallDup) {
    let mut previous_state = cmpxchg(d, EFILE_STATE_BUSY, EFILE_STATE_IDLE, Ordering::Acquire);
    if previous_state == EFILE_STATE_IDLE {
        dc_dup.result = efile_dup_handle(env, d, &mut dc_dup.handle);
        previous_state = cmpxchg(d, EFILE_STATE_IDLE, EFILE_STATE_BUSY, Ordering::Release);
        debug_assert_ne!(previous_state, EFILE_STATE_IDLE);
        if previous_state == EFILE_STATE_CLOSE_PENDING {
            // Here and in file_handle_wrapper are the only points where a change from
            // CLOSE_PENDING is possible, and we're running synchronously, so we can't race
            // with anything else here.
            let mut ignored = 0;
            d.common.state.store(EFILE_STATE_CLOSED, Ordering::Release);
            efile_close(d, &mut ignored);
        }
    } else {
        // CLOSE_PENDING should be impossible at this point since it requires a transition
        // from BUSY; the only valid state here is CLOSED.
        debug_assert_eq!(previous_state, EFILE_STATE_CLOSED);
        dc_dup.result = libc::EINVAL;
    }
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:449-462 (dyncall), OTP-29.1.1.
extern "C" fn dyncall(env: *mut ErlNifEnv, obj: *mut c_void, data: *mut c_void) {
    let d = raw::callback_object(obj);
    let dc = raw::dyncall_data(data);
    match dc.op {
        raw::PRIM_FILE_NIF_DYNCALL_DUP => dyncall_dup(env, d, raw::dyncall_dup_data(data)),
        _ => dc.result = libc::ENOTSUP,
    }
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:464-474 (efile_filetype_to_atom),
// OTP-29.1.1.
fn efile_filetype_to_atom(r#type: u32) -> Term {
    match r#type {
        EFILE_FILETYPE_DEVICE => AM_DEVICE.get(),
        EFILE_FILETYPE_DIRECTORY => AM_DIRECTORY.get(),
        EFILE_FILETYPE_REGULAR => AM_REGULAR.get(),
        EFILE_FILETYPE_SYMLINK => AM_SYMLINK.get(),
        _ => AM_OTHER.get(),
    }
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:476-486 (efile_access_to_atom),
// OTP-29.1.1.
fn efile_access_to_atom(r#type: u32) -> Term {
    if r#type & EFILE_ACCESS_READ != 0 && r#type & EFILE_ACCESS_WRITE == 0 {
        AM_READ.get()
    } else if r#type & EFILE_ACCESS_WRITE != 0 && r#type & EFILE_ACCESS_READ == 0 {
        AM_WRITE.get()
    } else if r#type & EFILE_ACCESS_READ_WRITE != 0 {
        AM_READ_WRITE.get()
    } else {
        AM_NONE.get()
    }
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:488-526 (efile_translate_modelist),
// OTP-29.1.1.
fn efile_translate_modelist(env: *mut ErlNifEnv, mut list: Term) -> u32 {
    let mut modes = 0;
    let (mut head, mut tail) = (Term::NIL, Term::NIL);
    while arinsal_nif::enif_get_list_cell(env, list, &mut head, &mut tail) != 0 {
        let is = |atom: &StaticTerm| arinsal_nif::enif_is_identical(head, atom.get()) != 0;
        if is(&AM_READ) {
            modes |= EFILE_MODE_READ;
        } else if is(&AM_WRITE) {
            modes |= EFILE_MODE_WRITE;
        } else if is(&AM_EXCLUSIVE) {
            modes |= EFILE_MODE_EXCLUSIVE;
        } else if is(&AM_APPEND) {
            modes |= EFILE_MODE_APPEND;
        } else if is(&AM_SYNC) {
            modes |= EFILE_MODE_SYNC;
        } else if is(&AM_SKIP_TYPE_CHECK) {
            modes |= EFILE_MODE_SKIP_TYPE_CHECK;
        } else if is(&AM_DIRECTORY) {
            modes |= EFILE_MODE_DIRECTORY;
        }
        // Modes like 'raw', 'ram', 'delayed_writes' etc are handled further up the chain.
        list = tail;
    }
    if modes & (EFILE_MODE_APPEND | EFILE_MODE_EXCLUSIVE) != 0 {
        // 'append' and 'exclusive' are documented as "open for writing."
        modes |= EFILE_MODE_WRITE;
    } else if modes & EFILE_MODE_READ_WRITE == 0 {
        // Defaulting to read if !(W|R) is undocumented, but specifically tested against in
        // file_SUITE.
        modes |= EFILE_MODE_READ;
    }
    modes
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:528-556 (create_ref_or_error_tuple),
// OTP-29.1.1.
fn create_ref_or_error_tuple(env: *mut ErlNifEnv, d: Efile) -> Term {
    let controlling_process = raw::enif_self(env).unwrap_or(Term::NIL);
    if raw::monitor_process(env, d, &controlling_process) != 0 {
        // We need to close the file manually as we haven't registered a destructor.
        let mut ignored = 0;
        d.common.state.store(EFILE_STATE_CLOSED, Ordering::Release);
        efile_close(d, &mut ignored);
        return posix_error_to_tuple(env, libc::EINVAL);
    }
    // Note that we do not call enif_release_resource at this point. While it's normally
    // safe to leave resource management to the GC, efile_close is a blocking operation
    // which must not be done in the GC callback, and we can't defer it as the resource is
    // gone as soon as it returns.
    //
    // We instead keep the resource alive until efile_close is called, after which it's
    // safe to leave things to the GC. If the controlling process were to die before the
    // user had a chance to close their file, the above monitor will tell the
    // erts_prim_file process to close it for them.
    let result = raw::make_resource(env, d);
    tuple(env, &[AM_OK.get(), result])
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:558-578 (open_nif), OTP-29.1.1.
extern "C" fn open_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 2);
    if arinsal_nif::enif_is_list(env, argv[1]) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let modes = efile_translate_modelist(env, argv[1]);
    let path = match efile_marshal_path(env, argv[0]) {
        Ok(path) => path,
        Err(posix_errno) => return posix_error_to_tuple(env, posix_errno),
    };
    match efile_open(&path, modes, efile_resource_type()) {
        Ok(d) => create_ref_or_error_tuple(env, d),
        Err(posix_errno) => posix_error_to_tuple(env, posix_errno),
    }
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:580-600 (file_desc_to_ref_nif),
// OTP-29.1.1.
extern "C" fn file_desc_to_ref_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 1);
    if arinsal_nif::enif_is_number(env, argv[0]) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let mut fd = 0;
    if arinsal_nif::enif_get_int(env, argv[0], &mut fd) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    match efile_from_fd(fd, efile_resource_type()) {
        Ok(d) => create_ref_or_error_tuple(env, d),
        Err(posix_errno) => posix_error_to_tuple(env, posix_errno),
    }
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:602-630 (close_nif), OTP-29.1.1.
extern "C" fn close_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 1);
    let Some(d) = get_file_data(env, argv[0]) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let previous_state = cmpxchg(d, EFILE_STATE_CLOSED, EFILE_STATE_IDLE, Ordering::Acquire);
    if previous_state == EFILE_STATE_IDLE {
        let mut error = 0;
        raw::demonitor_process(env, d);
        if !efile_close(d, &mut error) {
            return posix_error_to_tuple(env, error);
        }
        AM_OK.get()
    } else {
        // CLOSE_PENDING should be impossible at this point since it requires a transition
        // from BUSY; the only valid state here is CLOSED.
        debug_assert_eq!(previous_state, EFILE_STATE_CLOSED);
        posix_error_to_tuple(env, libc::EINVAL)
    }
}

/// `enif_alloc_binary(size, &result)`.
fn alloc_binary(size: i64) -> Option<ErlNifBinary> {
    let mut result = ErlNifBinary::default();
    let size = usize::try_from(size).ok()?;
    (arinsal_nif::enif_alloc_binary(size, &mut result) != 0).then_some(result)
}

/// `bytes_read < size && !enif_realloc_binary(&result, bytes_read)` is an internal error.
fn shrink_binary(result: &mut ErlNifBinary, bytes_read: usize, what: &str) {
    if bytes_read < result.size && arinsal_nif::enif_realloc_binary(result, bytes_read) == 0 {
        panic!("Failed to shrink {what} result.");
    }
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:632-669 (read_nif_impl), OTP-29.1.1.
fn read_nif_impl(d: Efile, env: *mut ErlNifEnv, argv: &[Term]) -> Term {
    debug_assert_eq!(argv.len(), 1);
    if arinsal_nif::enif_is_number(env, argv[0]) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let mut block_size = 0;
    if arinsal_nif::enif_get_int64(env, argv[0], &mut block_size) == 0 || block_size < 0 {
        return posix_error_to_tuple(env, libc::EINVAL);
    }
    let Some(mut result) = alloc_binary(block_size) else {
        return posix_error_to_tuple(env, libc::ENOMEM);
    };
    let mut read_vec = [IoSliceMut::new(raw::binary_bytes_mut(&mut result))];
    let bytes_read = efile_readv(d, &mut read_vec);
    debug_assert!(bytes_read <= block_size);
    if bytes_read < 0 {
        arinsal_nif::enif_release_binary(&mut result);
        return posix_error_to_tuple(env, d.common.posix_errno.load(Ordering::Relaxed));
    } else if bytes_read == 0 {
        arinsal_nif::enif_release_binary(&mut result);
        return AM_EOF.get();
    }
    shrink_binary(&mut result, bytes_read as usize, "read");
    let bin = arinsal_nif::enif_make_binary(env, &mut result);
    tuple(env, &[AM_OK.get(), bin])
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:671-694 (write_nif_impl), OTP-29.1.1.
fn write_nif_impl(d: Efile, env: *mut ErlNifEnv, argv: &[Term]) -> Term {
    debug_assert_eq!(argv.len(), 1);
    raw::with_iovec(env, argv[0], |input, tail| {
        let bytes_written = efile_writev(d, input);
        if bytes_written < 0 {
            return posix_error_to_tuple(env, d.common.posix_errno.load(Ordering::Relaxed));
        }
        if arinsal_nif::enif_is_empty_list(env, tail) == 0 {
            debug_assert!(bytes_written > 0);
            return tuple(env, &[AM_CONTINUE.get(), tail]);
        }
        AM_OK.get()
    })
    .unwrap_or_else(|| arinsal_nif::enif_make_badarg(env))
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:696-733 (pread_nif_impl), OTP-29.1.1.
fn pread_nif_impl(d: Efile, env: *mut ErlNifEnv, argv: &[Term]) -> Term {
    debug_assert_eq!(argv.len(), 2);
    if arinsal_nif::enif_is_number(env, argv[0]) == 0
        || arinsal_nif::enif_is_number(env, argv[1]) == 0
    {
        return arinsal_nif::enif_make_badarg(env);
    }
    let (mut offset, mut block_size) = (0, 0);
    if arinsal_nif::enif_get_int64(env, argv[0], &mut offset) == 0
        || arinsal_nif::enif_get_int64(env, argv[1], &mut block_size) == 0
        || (offset < 0 || block_size < 0)
    {
        return posix_error_to_tuple(env, libc::EINVAL);
    }
    let Some(mut result) = alloc_binary(block_size) else {
        return posix_error_to_tuple(env, libc::ENOMEM);
    };
    let mut read_vec = [IoSliceMut::new(raw::binary_bytes_mut(&mut result))];
    let bytes_read = efile_preadv(d, offset, &mut read_vec);
    if bytes_read < 0 {
        arinsal_nif::enif_release_binary(&mut result);
        return posix_error_to_tuple(env, d.common.posix_errno.load(Ordering::Relaxed));
    } else if bytes_read == 0 {
        arinsal_nif::enif_release_binary(&mut result);
        return AM_EOF.get();
    }
    shrink_binary(&mut result, bytes_read as usize, "pread");
    let bin = arinsal_nif::enif_make_binary(env, &mut result);
    tuple(env, &[AM_OK.get(), bin])
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:735-764 (pwrite_nif_impl), OTP-29.1.1.
fn pwrite_nif_impl(d: Efile, env: *mut ErlNifEnv, argv: &[Term]) -> Term {
    debug_assert_eq!(argv.len(), 2);
    if arinsal_nif::enif_is_number(env, argv[0]) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    raw::with_iovec(env, argv[1], |input, tail| {
        let mut offset = 0;
        if arinsal_nif::enif_get_int64(env, argv[0], &mut offset) == 0 || offset < 0 {
            return posix_error_to_tuple(env, libc::EINVAL);
        }
        let bytes_written = efile_pwritev(d, offset, input);
        if bytes_written < 0 {
            return posix_error_to_tuple(env, d.common.posix_errno.load(Ordering::Relaxed));
        }
        if arinsal_nif::enif_is_empty_list(env, tail) == 0 {
            debug_assert!(bytes_written > 0);
            let written = arinsal_nif::enif_make_int64(env, bytes_written);
            return tuple(env, &[AM_CONTINUE.get(), written, tail]);
        }
        AM_OK.get()
    })
    .unwrap_or_else(|| arinsal_nif::enif_make_badarg(env))
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:766-791 (seek_nif_impl), OTP-29.1.1.
fn seek_nif_impl(d: Efile, env: *mut ErlNifEnv, argv: &[Term]) -> Term {
    debug_assert_eq!(argv.len(), 2);
    let mut offset = 0;
    if arinsal_nif::enif_get_int64(env, argv[1], &mut offset) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let seek = if arinsal_nif::enif_is_identical(argv[0], AM_BOF.get()) != 0 {
        EfileSeek::Bof
    } else if arinsal_nif::enif_is_identical(argv[0], AM_CUR.get()) != 0 {
        EfileSeek::Cur
    } else if arinsal_nif::enif_is_identical(argv[0], AM_EOF.get()) != 0 {
        EfileSeek::Eof
    } else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let mut new_position = 0;
    if !efile_seek(d, seek, offset, &mut new_position) {
        return posix_error_to_tuple(env, d.common.posix_errno.load(Ordering::Relaxed));
    }
    let position = arinsal_nif::enif_make_uint64(env, new_position as u64);
    tuple(env, &[AM_OK.get(), position])
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:793-806 (sync_nif_impl), OTP-29.1.1.
fn sync_nif_impl(d: Efile, env: *mut ErlNifEnv, argv: &[Term]) -> Term {
    debug_assert_eq!(argv.len(), 1);
    let mut data_only = 0;
    if arinsal_nif::enif_get_int(env, argv[0], &mut data_only) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    if !efile_sync(d, data_only) {
        return posix_error_to_tuple(env, d.common.posix_errno.load(Ordering::Relaxed));
    }
    AM_OK.get()
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:808-816 (truncate_nif_impl), OTP-29.1.1.
fn truncate_nif_impl(d: Efile, env: *mut ErlNifEnv, argv: &[Term]) -> Term {
    debug_assert!(argv.is_empty());
    if !efile_truncate(d) {
        return posix_error_to_tuple(env, d.common.posix_errno.load(Ordering::Relaxed));
    }
    AM_OK.get()
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:818-838 (allocate_nif_impl), OTP-29.1.1.
fn allocate_nif_impl(d: Efile, env: *mut ErlNifEnv, argv: &[Term]) -> Term {
    debug_assert_eq!(argv.len(), 2);
    if arinsal_nif::enif_is_number(env, argv[0]) == 0
        || arinsal_nif::enif_is_number(env, argv[1]) == 0
    {
        return arinsal_nif::enif_make_badarg(env);
    }
    let (mut offset, mut length) = (0, 0);
    if arinsal_nif::enif_get_int64(env, argv[0], &mut offset) == 0
        || arinsal_nif::enif_get_int64(env, argv[1], &mut length) == 0
        || (offset < 0 || length < 0)
    {
        return posix_error_to_tuple(env, libc::EINVAL);
    }
    if !efile_allocate(d, offset, length) {
        return posix_error_to_tuple(env, d.common.posix_errno.load(Ordering::Relaxed));
    }
    AM_OK.get()
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:840-880 (advise_nif_impl), OTP-29.1.1.
fn advise_nif_impl(d: Efile, env: *mut ErlNifEnv, argv: &[Term]) -> Term {
    debug_assert_eq!(argv.len(), 3);
    if arinsal_nif::enif_is_number(env, argv[0]) == 0
        || arinsal_nif::enif_is_number(env, argv[1]) == 0
    {
        return arinsal_nif::enif_make_badarg(env);
    }
    let (mut offset, mut length) = (0, 0);
    if arinsal_nif::enif_get_int64(env, argv[0], &mut offset) == 0
        || arinsal_nif::enif_get_int64(env, argv[1], &mut length) == 0
        || (offset < 0 || length < 0)
    {
        return posix_error_to_tuple(env, libc::EINVAL);
    }
    let is = |atom: &StaticTerm| arinsal_nif::enif_is_identical(argv[2], atom.get()) != 0;
    let advise = if is(&AM_NORMAL) {
        EfileAdvise::Normal
    } else if is(&AM_RANDOM) {
        EfileAdvise::Random
    } else if is(&AM_SEQUENTIAL) {
        EfileAdvise::Sequential
    } else if is(&AM_WILL_NEED) {
        EfileAdvise::WillNeed
    } else if is(&AM_DONT_NEED) {
        EfileAdvise::DontNeed
    } else if is(&AM_NO_REUSE) {
        EfileAdvise::NoReuse
    } else {
        // The tests check for EINVAL instead of badarg. Sigh.
        return posix_error_to_tuple(env, libc::EINVAL);
    };
    if !efile_advise(d, offset, length, advise) {
        return posix_error_to_tuple(env, d.common.posix_errno.load(Ordering::Relaxed));
    }
    AM_OK.get()
}

/// This undocumented function reads a pointer and then reads the data block described by
/// said pointer: `<<Size:1/integer-unit:32, Offset:1/integer-unit:32>>`, where Offset is the
/// absolute address of the data block.
///
/// If we fail to read the pointer block in its entirety, or the provided max_payload_size
/// is larger than Size, we return eof. If we fail to read any data whatsoever at Offset, we
/// return `{ok, {Size, Offset, eof}}`, otherwise `{ok, {Size, Offset, Data}}`.
// Port of erts/emulator/nifs/common/prim_file_nif.c:882-970 (ipread_s32bu_p32bu_nif_impl),
// OTP-29.1.1.
fn ipread_s32bu_p32bu_nif_impl(d: Efile, env: *mut ErlNifEnv, argv: &[Term]) -> Term {
    debug_assert_eq!(argv.len(), 2);
    if arinsal_nif::enif_is_number(env, argv[0]) == 0
        || arinsal_nif::enif_is_number(env, argv[1]) == 0
    {
        return arinsal_nif::enif_make_badarg(env);
    }
    let (payload_size, payload_offset) = {
        let (mut max_payload_size, mut pointer_offset) = (0, 0);
        let mut pointer_block = [0u8; 8];
        if arinsal_nif::enif_get_int64(env, argv[0], &mut pointer_offset) == 0
            || arinsal_nif::enif_get_int64(env, argv[1], &mut max_payload_size) == 0
            || (pointer_offset < 0 || max_payload_size >= 1 << 31)
        {
            return posix_error_to_tuple(env, libc::EINVAL);
        }
        let mut read_vec = [IoSliceMut::new(&mut pointer_block)];
        let bytes_read = efile_preadv(d, pointer_offset, &mut read_vec);
        if bytes_read < 0 {
            return posix_error_to_tuple(env, d.common.posix_errno.load(Ordering::Relaxed));
        } else if bytes_read < pointer_block.len() as i64 {
            return AM_EOF.get();
        }
        let payload_size = u32::from_be_bytes([
            pointer_block[0],
            pointer_block[1],
            pointer_block[2],
            pointer_block[3],
        ]);
        let payload_offset = u32::from_be_bytes([
            pointer_block[4],
            pointer_block[5],
            pointer_block[6],
            pointer_block[7],
        ]);
        if i64::from(payload_size) > max_payload_size {
            return AM_EOF.get();
        }
        (payload_size, payload_offset)
    };
    let Some(mut payload) = alloc_binary(i64::from(payload_size)) else {
        return posix_error_to_tuple(env, libc::ENOMEM);
    };
    let mut read_vec = [IoSliceMut::new(raw::binary_bytes_mut(&mut payload))];
    let bytes_read = efile_preadv(d, i64::from(payload_offset), &mut read_vec);
    let size = arinsal_nif::enif_make_uint(env, payload_size);
    let offset = arinsal_nif::enif_make_uint(env, payload_offset);
    if bytes_read < 0 {
        arinsal_nif::enif_release_binary(&mut payload);
        return posix_error_to_tuple(env, d.common.posix_errno.load(Ordering::Relaxed));
    } else if bytes_read == 0 {
        arinsal_nif::enif_release_binary(&mut payload);
        let block = tuple(env, &[size, offset, AM_EOF.get()]);
        return tuple(env, &[AM_OK.get(), block]);
    }
    shrink_binary(&mut payload, bytes_read as usize, "ipread payload");
    let data = arinsal_nif::enif_make_binary(env, &mut payload);
    let block = tuple(env, &[size, offset, data]);
    tuple(env, &[AM_OK.get(), block])
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:972-976 (get_handle_nif_impl),
// OTP-29.1.1.
fn get_handle_nif_impl(d: Efile, env: *mut ErlNifEnv, argv: &[Term]) -> Term {
    debug_assert!(argv.is_empty());
    efile_get_handle(env, d)
}

/// `#file_info` as declared in file.hrl.
// Port of erts/emulator/nifs/common/prim_file_nif.c:978-998 (build_file_info), OTP-29.1.1.
fn build_file_info(env: *mut ErlNifEnv, info: &EfileFileinfo) -> Term {
    let time =
        |t: i64| arinsal_nif::enif_make_int64(env, t.clamp(EFILE_MIN_FILETIME, EFILE_MAX_FILETIME));
    let uint = |n: u32| arinsal_nif::enif_make_uint(env, n);
    tuple(
        env,
        &[
            AM_FILE_INFO.get(),
            arinsal_nif::enif_make_uint64(env, info.size as u64),
            efile_filetype_to_atom(info.r#type),
            efile_access_to_atom(info.access),
            time(info.a_time),
            time(info.m_time),
            time(info.c_time),
            uint(info.mode),
            uint(info.links),
            uint(info.major_device),
            uint(info.minor_device),
            uint(info.inode),
            uint(info.uid),
            uint(info.gid),
        ],
    )
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1000-1018 (read_info_nif), OTP-29.1.1.
extern "C" fn read_info_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 2);
    let mut follow_links = 0;
    if arinsal_nif::enif_get_int(env, argv[1], &mut follow_links) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let mut info = EfileFileinfo::default();
    let posix_errno = match efile_marshal_path(env, argv[0]) {
        Ok(path) => efile_read_info(&path, follow_links != 0, &mut info),
        Err(posix_errno) => posix_errno,
    };
    if posix_errno != 0 {
        return posix_error_to_tuple(env, posix_errno);
    }
    build_file_info(env, &info)
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1020-1030 (read_handle_info_nif_impl),
// OTP-29.1.1.
fn read_handle_info_nif_impl(d: Efile, env: *mut ErlNifEnv, argv: &[Term]) -> Term {
    debug_assert!(argv.is_empty());
    let mut info = EfileFileinfo::default();
    let posix_errno = efile_read_handle_info(d, &mut info);
    if posix_errno != 0 {
        return posix_error_to_tuple(env, posix_errno);
    }
    build_file_info(env, &info)
}

/// `efile_marshal_path` of every path argument, then `op`; the first non-zero errno is
/// returned as `{error, Posix}`, success as `ok`.
fn path_op<const N: usize>(
    env: *mut ErlNifEnv,
    argv: &[Term],
    op: impl FnOnce([&crate::raw::EfilePath; N]) -> PosixErrno,
) -> Term {
    let mut paths: [Option<crate::raw::EfilePath>; N] = std::array::from_fn(|_| None);
    for (slot, &arg) in paths.iter_mut().zip(argv) {
        match efile_marshal_path(env, arg) {
            Ok(path) => *slot = Some(path),
            Err(posix_errno) => return posix_error_to_tuple(env, posix_errno),
        }
    }
    let paths = std::array::from_fn(|i| paths[i].as_ref().expect("marshalled above"));
    match op(paths) {
        0 => AM_OK.get(),
        posix_errno => posix_error_to_tuple(env, posix_errno),
    }
}

/// `efile_marshal_path(argv[0])`, then `op`; `{ok, Result}` or `{error, Posix}`.
fn path_result_op(
    env: *mut ErlNifEnv,
    path: Term,
    op: impl FnOnce(&crate::raw::EfilePath) -> Result<Term, PosixErrno>,
) -> Term {
    let result = efile_marshal_path(env, path).and_then(|path| op(&path));
    match result {
        Ok(result) => tuple(env, &[AM_OK.get(), result]),
        Err(posix_errno) => posix_error_to_tuple(env, posix_errno),
    }
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1032-1049 (set_permissions_nif),
// OTP-29.1.1.
extern "C" fn set_permissions_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 2);
    let mut permissions = 0;
    if arinsal_nif::enif_get_uint(env, argv[1], &mut permissions) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    path_op(env, argv, |[path]| efile_set_permissions(path, permissions))
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1051-1067 (set_owner_nif), OTP-29.1.1.
extern "C" fn set_owner_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 3);
    let (mut uid, mut gid) = (0, 0);
    if arinsal_nif::enif_get_int(env, argv[1], &mut uid) == 0
        || arinsal_nif::enif_get_int(env, argv[2], &mut gid) == 0
    {
        return arinsal_nif::enif_make_badarg(env);
    }
    path_op(env, argv, |[path]| efile_set_owner(path, uid, gid))
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1069-1087 (set_time_nif), OTP-29.1.1.
extern "C" fn set_time_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 4);
    let (mut accessed, mut modified, mut created) = (0, 0, 0);
    if arinsal_nif::enif_get_int64(env, argv[1], &mut accessed) == 0
        || arinsal_nif::enif_get_int64(env, argv[2], &mut modified) == 0
        || arinsal_nif::enif_get_int64(env, argv[3], &mut created) == 0
    {
        return arinsal_nif::enif_make_badarg(env);
    }
    path_op(env, argv, |[path]| {
        efile_set_time(path, accessed, modified, created)
    })
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1089-1102 (read_link_nif), OTP-29.1.1.
extern "C" fn read_link_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 1);
    path_result_op(env, argv[0], |path| efile_read_link(env, path))
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1104-1117 (list_dir_nif), OTP-29.1.1.
extern "C" fn list_dir_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 1);
    path_result_op(env, argv[0], |path| efile_list_dir(env, path))
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1119-1133 (rename_nif), OTP-29.1.1.
extern "C" fn rename_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 2);
    path_op(env, argv, |[existing_path, new_path]| {
        efile_rename(existing_path, new_path)
    })
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1135-1149 (make_hard_link_nif),
// OTP-29.1.1.
extern "C" fn make_hard_link_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 2);
    path_op(env, argv, |[existing_path, new_path]| {
        efile_make_hard_link(existing_path, new_path)
    })
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1151-1165 (make_soft_link_nif),
// OTP-29.1.1.
extern "C" fn make_soft_link_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 2);
    path_op(env, argv, |[existing_path, new_path]| {
        efile_make_soft_link(existing_path, new_path)
    })
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1167-1179 (make_dir_nif), OTP-29.1.1.
extern "C" fn make_dir_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 1);
    path_op(env, argv, |[path]| efile_make_dir(path))
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1181-1193 (del_file_nif), OTP-29.1.1.
extern "C" fn del_file_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 1);
    path_op(env, argv, |[path]| efile_del_file(path))
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1195-1207 (del_dir_nif), OTP-29.1.1.
extern "C" fn del_dir_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 1);
    path_op(env, argv, |[path]| efile_del_dir(path))
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1209-1223 (get_device_cwd_nif),
// OTP-29.1.1.
extern "C" fn get_device_cwd_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 1);
    let mut device_index = 0;
    if arinsal_nif::enif_get_int(env, argv[0], &mut device_index) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    match efile_get_device_cwd(env, device_index) {
        Ok(result) => tuple(env, &[AM_OK.get(), result]),
        Err(posix_errno) => posix_error_to_tuple(env, posix_errno),
    }
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1225-1235 (get_cwd_nif), OTP-29.1.1.
extern "C" fn get_cwd_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    debug_assert_eq!(raw::args(argc, argv).len(), 0);
    match efile_get_cwd(env) {
        Ok(result) => tuple(env, &[AM_OK.get(), result]),
        Err(posix_errno) => posix_error_to_tuple(env, posix_errno),
    }
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1237-1249 (set_cwd_nif), OTP-29.1.1.
extern "C" fn set_cwd_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 1);
    path_op(env, argv, |[path]| efile_set_cwd(path))
}

/// Reads an entire file into `result`, stopping after `size` bytes or EOF. It will read
/// until EOF if size is 0.
// Port of erts/emulator/nifs/common/prim_file_nif.c:1251-1306 (read_file), OTP-29.1.1.
fn read_file(d: Efile, size: usize, result: &mut ErlNifBinary) -> PosixErrno {
    let initial_buffer_size = if size == 0 { 16 << 10 } else { size };
    if arinsal_nif::enif_alloc_binary(initial_buffer_size, result) == 0 {
        return libc::ENOMEM;
    }
    let mut bytes_read: usize = 0;
    loop {
        let mut read_vec = [IoSliceMut::new(
            &mut raw::binary_bytes_mut(result)[bytes_read..],
        )];
        let block_bytes_read = efile_readv(d, &mut read_vec);
        if block_bytes_read < 0 {
            arinsal_nif::enif_release_binary(result);
            return d.common.posix_errno.load(Ordering::Relaxed);
        }
        bytes_read += block_bytes_read as usize;
        if (block_bytes_read as usize) < result.size - bytes_read {
            // EOF
            break;
        } else if bytes_read == size {
            break;
        }
        if arinsal_nif::enif_realloc_binary(result, bytes_read * 2) == 0 {
            arinsal_nif::enif_release_binary(result);
            return libc::ENOMEM;
        }
    }
    // The file may have shrunk since we queried its size, so we have to do this even when
    // the size is known.
    shrink_binary(result, bytes_read, "read_file");
    0
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1308-1342 (read_file_nif), OTP-29.1.1.
extern "C" fn read_file_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 1);
    let path = match efile_marshal_path(env, argv[0]) {
        Ok(path) => path,
        Err(posix_errno) => return posix_error_to_tuple(env, posix_errno),
    };
    let d = match efile_open(&path, EFILE_MODE_READ, efile_resource_type()) {
        Ok(d) => d,
        Err(posix_errno) => return posix_error_to_tuple(env, posix_errno),
    };
    // read_file() wants to know the file size, so retrieve it now from the open file
    // handle. In theory, efile_read_handle_info() may fail with ENOTSUP, fall back to the
    // "unknown size" logic if that happens.
    let mut info = EfileFileinfo::default();
    if efile_read_handle_info(d, &mut info) != 0 {
        info.size = 0;
    }
    let mut result = ErlNifBinary::default();
    let posix_errno = read_file(d, info.size as usize, &mut result);
    let mut ignored = 0;
    d.common.state.store(EFILE_STATE_CLOSED, Ordering::Release);
    efile_close(d, &mut ignored);
    if posix_errno != 0 {
        return posix_error_to_tuple(env, posix_errno);
    }
    let bin = arinsal_nif::enif_make_binary(env, &mut result);
    tuple(env, &[AM_OK.get(), bin])
}

// Port of erts/emulator/nifs/common/prim_file_nif.c:1344-1357 (altname_nif), OTP-29.1.1.
extern "C" fn altname_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    debug_assert_eq!(argv.len(), 1);
    path_result_op(env, argv[0], |path| efile_altname(env, path))
}
