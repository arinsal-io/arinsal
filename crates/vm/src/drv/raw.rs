//! Driver entry, callback ABI, and Unix driver loading.
// Port of erts/emulator/beam/io.c, erl_driver.h, erl_bif_ddll.c, and
// erts/emulator/sys/unix/erl_unix_sys_ddll.c, OTP-29.1.1.

#[macro_use]
mod export_macro;
pub(super) mod exports;
pub(super) mod exports_lib;

use super::{
    DrvData, DrvPortPtr, ERL_DE_DYNAMIC_ERROR_OFFSET, ERL_DE_ERROR_UNSPECIFIED,
    ERL_DE_LOAD_ERROR_BAD_NAME, ERL_DE_LOAD_ERROR_FAILED_INIT, ERL_DE_LOAD_ERROR_INCORRECT_VERSION,
    ERL_DE_LOAD_ERROR_NO_INIT, ERL_DE_NO_ERROR, ErlDrvEntry, ErlIOVec, io, layout, mem,
};
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ptr;

// SAFETY: an entry is read-only after it is built; its pointers name static strings and the
// driver's own functions, as a C `static struct erl_drv_entry` does.
unsafe impl Sync for ErlDrvEntry {}

/// Driver-wide initialization.
pub(crate) type InitFn = unsafe extern "C" fn() -> c_int;
/// Driver-wide finish callback.
pub(super) type VoidFn = unsafe extern "C" fn();
/// `ERL_SYS_DRV` start includes the `SysDriverOpts*` from `erts_open_driver`.
pub(crate) type StartFn = unsafe extern "C" fn(DrvPortPtr, *mut c_char, *mut c_void) -> DrvData;
/// A callback taking one driver-owned pointer.
pub(crate) type DrvFn1 = unsafe extern "C" fn(*mut c_void);
/// A callback taking driver data and one opaque pointer.
pub(crate) type DrvFn2 = unsafe extern "C" fn(*mut c_void, *mut c_void);
/// Driver byte output callback.
pub(crate) type OutputFn = unsafe extern "C" fn(DrvData, *mut c_char, usize);
/// Driver vector output callback.
pub(crate) type OutputvFn = unsafe extern "C" fn(DrvData, *mut ErlIOVec);
/// Driver control callback.
pub(crate) type ControlFn =
    unsafe extern "C" fn(DrvData, c_uint, *mut c_char, usize, *mut *mut c_char, usize) -> isize;
/// Driver call callback.
pub(super) type CallFn = unsafe extern "C" fn(
    DrvData,
    c_uint,
    *mut c_char,
    usize,
    *mut *mut c_char,
    usize,
    *mut c_uint,
) -> isize;

/// Call a `void (*)(void *)` driver callback.
// Port of erts/emulator/beam/io.c, erl_port_task.c and erl_async.c, OTP-29.1.1.
pub(crate) fn call1(callback: DrvFn1, arg: *mut c_void) {
    // SAFETY: the library stays loaded while the port or job exists, and the argument
    // is the pointer supplied by that driver.
    unsafe { callback(arg) }
}

/// Call a `void (*)(void *, void *)` driver callback.
// Port of erts/emulator/beam/io.c, erl_port_task.c and erl_async.c, OTP-29.1.1.
pub(crate) fn call2(callback: DrvFn2, first: *mut c_void, second: *mut c_void) {
    // SAFETY: the library stays loaded and both arguments are the driver data, event,
    // or job data for this callback.
    unsafe { callback(first, second) }
}

/// Invoke the start callback with the port locked.
// Port of erts/emulator/beam/io.c (erts_open_driver), OTP-29.1.1.
pub(super) fn call_driver_start(
    start: StartFn,
    port: DrvPortPtr,
    command: &mut [u8],
    opts: *mut c_void,
) -> DrvData {
    // SAFETY: command contains its NUL terminator, port stays registered, and opts is the
    // opener's SysDriverOpts pointer.
    unsafe { start(port, command.as_mut_ptr().cast(), opts) }
}

/// Invoke the byte output callback with the port locked.
// Port of erts/emulator/beam/io.c (call_driver_output), OTP-29.1.1.
pub(super) fn call_driver_output(output: OutputFn, drv_data: DrvData, data: &mut [u8]) {
    // SAFETY: data and its trailing guard byte outlive the call; drv_data came from start.
    unsafe { output(drv_data, data.as_mut_ptr().cast(), data.len()) }
}

/// Invoke the vector output callback with the port locked.
// Port of erts/emulator/beam/io.c (call_driver_outputv), OTP-29.1.1.
pub(super) fn call_driver_outputv(outputv: OutputvFn, drv_data: DrvData, ev: &mut ErlIOVec) {
    // SAFETY: ev, its arrays, and the referenced binaries remain live throughout this call.
    unsafe { outputv(drv_data, ev) }
}

/// Invoke the control callback with the port locked.
// Port of erts/emulator/beam/io.c (call_driver_control), OTP-29.1.1.
pub(super) fn call_driver_control(
    control: ControlFn,
    drv_data: DrvData,
    command: c_uint,
    data: &mut [u8],
    reply: &mut *mut c_char,
    reply_size: usize,
) -> isize {
    // SAFETY: drv_data belongs to the locked port and both buffers remain live across the call.
    unsafe {
        control(
            drv_data,
            command,
            data.as_mut_ptr().cast(),
            data.len(),
            reply,
            reply_size,
        )
    }
}

/// Invoke the external-term call callback with the port locked.
// Port of erts/emulator/beam/io.c (call_driver_call), OTP-29.1.1.
pub(super) fn call_driver_call(
    call: CallFn,
    drv_data: DrvData,
    command: c_uint,
    data: &mut [u8],
    reply: &mut *mut c_char,
    reply_size: usize,
    flags: &mut c_uint,
) -> isize {
    // SAFETY: drv_data belongs to the locked port and both buffers remain live across the call.
    unsafe {
        call(
            drv_data,
            command,
            data.as_mut_ptr().cast(),
            data.len(),
            reply,
            reply_size,
            flags,
        )
    }
}

// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (find_errcode), OTP-29.1.1.
fn find_errcode(list: &mut io::DriverListWrite, text: &str) -> i32 {
    ERL_DE_DYNAMIC_ERROR_OFFSET - list.find_errcode(text) as i32
}

fn last_dlerror() -> Option<String> {
    // SAFETY: dlerror returns null or a NUL-terminated thread-local string.
    let text = unsafe { libc::dlerror() };
    mem::cstr(text).map(|text| text.to_string_lossy().into_owned())
}

/// Write the library handle on success and return the system DDLL status.
// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_open,
// erts_sys_ddll_open_noext), OTP-29.1.1.
pub(crate) fn dl_open(list: &mut io::DriverListWrite, full_name: &[u8], handle: &mut usize) -> i32 {
    let mut dlname = full_name.to_vec();
    dlname.extend_from_slice(b".so");
    let Ok(path) = CString::new(dlname) else {
        return ERL_DE_ERROR_UNSPECIFIED;
    };
    last_dlerror();
    // SAFETY: path is a NUL-terminated name and the caller holds erts_driver_list_lock.
    let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    *handle = library as usize;
    if !library.is_null() {
        return ERL_DE_NO_ERROR;
    }
    let text = last_dlerror().unwrap_or_default();
    let mut shown = text.as_str();
    if let Some(rest) = text.strip_prefix(path.to_string_lossy().as_ref()) {
        let rest = rest.trim_start_matches([':', ' ']);
        if !rest.is_empty() {
            shown = rest;
        }
    }
    find_errcode(list, shown)
}

/// Write the symbol address on success and return the system DDLL status.
// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_sym2), OTP-29.1.1.
pub(crate) fn dl_sym(
    list: &mut io::DriverListWrite,
    handle: usize,
    name: &CStr,
    function: &mut *mut c_void,
) -> i32 {
    last_dlerror();
    // SAFETY: handle is a live dlopen handle under the driver list lock, and name is NUL-terminated.
    let symbol = unsafe { libc::dlsym(handle as *mut c_void, name.as_ptr()) };
    match last_dlerror() {
        Some(text) => find_errcode(list, &text),
        None => {
            *function = symbol;
            ERL_DE_NO_ERROR
        }
    }
}

/// Close the library and return the system DDLL status.
// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_close2), OTP-29.1.1.
pub(crate) fn dl_close(list: &mut io::DriverListWrite, handle: usize) -> i32 {
    last_dlerror();
    // SAFETY: the handle came from dlopen and no code from it runs any more.
    if unsafe { libc::dlclose(handle as *mut c_void) } == 0 {
        return ERL_DE_NO_ERROR;
    }
    match last_dlerror() {
        Some(text) => find_errcode(list, &text),
        None => {
            find_errcode(list, "unspecified error");
            ERL_DE_ERROR_UNSPECIFIED
        }
    }
}

// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_call_init), OTP-29.1.1.
fn call_init(function: *mut c_void) -> *const ErlDrvEntry {
    // SAFETY: the loader found the DRIVER_INIT symbol in the open library with this signature.
    let init: unsafe extern "C" fn() -> *const ErlDrvEntry =
        unsafe { std::mem::transmute(function) };
    // SAFETY: the library is still loaded; the entry has static lifetime within that library.
    unsafe { init() }
}

/// Open the library, validate its driver entry, and close it on failure.
// Port of erts/emulator/beam/erl_bif_ddll.c (do_load_driver_entry), OTP-29.1.1.
pub(crate) fn sys_ddll_load(
    list: &mut io::DriverListWrite,
    path: &[u8],
    name: &[u8],
) -> Result<(usize, *const ErlDrvEntry), i32> {
    let mut handle = 0;
    let status = dl_open(list, path, &mut handle);
    if status != ERL_DE_NO_ERROR {
        return Err(status);
    }
    let fail = |list: &mut io::DriverListWrite, code: i32| {
        dl_close(list, handle);
        Err(code)
    };
    // Port of erl_unix_sys_ddll.c (erts_sys_ddll_load_driver_init), OTP-29.1.1.
    let mut init = ptr::null_mut();
    if dl_sym(list, handle, c"driver_init", &mut init) != ERL_DE_NO_ERROR
        && dl_sym(list, handle, c"_driver_init", &mut init) != ERL_DE_NO_ERROR
    {
        return fail(list, ERL_DE_LOAD_ERROR_NO_INIT);
    }
    if init.is_null() {
        return fail(list, ERL_DE_LOAD_ERROR_NO_INIT);
    }
    let entry_ptr = call_init(init);
    let Some(entry) = mem::deref(entry_ptr).copied() else {
        return fail(list, ERL_DE_LOAD_ERROR_FAILED_INIT);
    };
    if entry.extended_marker as u32 != layout::ERL_DRV_EXTENDED_MARKER as u32
        || i64::from(entry.major_version) < layout::ERL_DRV_MIN_REQUIRED_MAJOR_VERSION_ON_LOAD
        || layout::ERL_DRV_EXTENDED_MAJOR_VERSION < i64::from(entry.major_version)
        || (layout::ERL_DRV_EXTENDED_MAJOR_VERSION == i64::from(entry.major_version)
            && layout::ERL_DRV_EXTENDED_MINOR_VERSION < i64::from(entry.minor_version))
    {
        return fail(list, ERL_DE_LOAD_ERROR_INCORRECT_VERSION);
    }
    if mem::cstr(entry.driver_name).map(CStr::to_bytes) != Some(name) {
        return fail(list, ERL_DE_LOAD_ERROR_BAD_NAME);
    }
    Ok((handle, entry_ptr))
}
