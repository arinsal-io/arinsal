//! Driver entry, callback ABI, and Unix driver loading.
// Port of erts/emulator/beam/io.c, erl_driver.h, erl_bif_ddll.c, and
// erts/emulator/sys/unix/erl_unix_sys_ddll.c, OTP-29.1.1.

#[macro_use]
mod export_macro;
pub(super) mod exports;
pub(super) mod exports_lib;

use super::{
    Driver, DrvData, DrvPortPtr, ERL_DE_LOAD_ERROR_BAD_NAME, ERL_DE_LOAD_ERROR_FAILED_INIT,
    ERL_DE_LOAD_ERROR_INCORRECT_VERSION, ERL_DE_LOAD_ERROR_NO_INIT, ERL_DE_NO_ERROR,
    ERL_ONHEAP_BINARY_LIMIT, ErlDrvEntry, ErlIOVec, PORT_CONTROL_FLAG_BINARY, Port, binary, io,
    layout, mem,
};
use arinsal_drv::erl_unix_sys_ddll::raw as ddll;
use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::mem::MaybeUninit;
use std::ptr;

// SAFETY: an entry is read-only after it is built; its pointers name static strings and the
// driver's own functions, as a C `static struct erl_drv_entry` does.
unsafe impl Sync for ErlDrvEntry {}

// SAFETY: the name and entry stay live with the driver. Only the links are mutated,
// under the driver list lock, and the driver's own mutex protects its ports.
unsafe impl Send for Driver {}
// SAFETY: shared readers use the same list-lock and driver lifetime rules as above.
unsafe impl Sync for Driver {}

// Port of erts/emulator/beam/io.c (get_current_port), OTP-29.1.1.
fn get_current_port() -> super::Port {
    crate::sched_data_key::erts_get_scheduler_data(|esdp| {
        let ptr = ptr::NonNull::new(esdp.current_port.get().cast_mut())
            .expect("driver readiness callback has a current port");
        // SAFETY: the scheduler is executing this locked port task and holds a port reference.
        unsafe { super::Port::from_ptr(ptr) }
    })
    .expect("driver readiness callback runs on a scheduler")
}

// Port of erts/emulator/beam/io.c (no_output_callback), OTP-29.1.1.
pub(super) extern "C" fn no_output_callback(_data: DrvData, _buf: *mut c_char, _len: usize) {}

// Port of erts/emulator/beam/io.c (report_missing_drv_callback), OTP-29.1.1.
fn report_missing_drv_callback(port: super::Port, kind: &str, callback: &str) {
    let driver = port.driver().name();
    let name = String::from_utf8_lossy(port.command_name());
    let command = if name == driver || name.is_empty() {
        String::new()
    } else {
        format!("({name}) ")
    };
    crate::utils::erts_send_error_to_logger_nogl(&format!(
        "#Port<0.{}>: {kind} driver '{driver}' {command}does not implement the {callback} callback!\n",
        port.number(),
    ));
}

// Port of erts/emulator/beam/io.c (no_ready_input_callback), OTP-29.1.1.
pub(super) extern "C" fn no_ready_input_callback(_data: DrvData, event: *mut c_void) {
    let port = get_current_port();
    report_missing_drv_callback(port, "Input", "ready_input()");
    super::driver_select(
        port,
        super::event_fd(event),
        super::SELECT_READ | super::SELECT_USE_NO_CALLBACK,
        false,
    );
}

// Port of erts/emulator/beam/io.c (no_ready_output_callback), OTP-29.1.1.
pub(super) extern "C" fn no_ready_output_callback(_data: DrvData, event: *mut c_void) {
    let port = get_current_port();
    report_missing_drv_callback(port, "Output", "ready_output()");
    super::driver_select(
        port,
        super::event_fd(event),
        super::SELECT_WRITE | super::SELECT_USE_NO_CALLBACK,
        false,
    );
}

// Port of erts/emulator/beam/io.c (no_timeout_callback), OTP-29.1.1.
pub(super) extern "C" fn no_timeout_callback(_data: DrvData) {}

// Port of erts/emulator/beam/io.c (no_stop_select_callback), OTP-29.1.1.
pub(super) extern "C" fn no_stop_select_callback(event: *mut c_void, private: *mut c_void) {
    let fd = super::event_fd(event);
    crate::utils::erts_send_error_to_logger_nogl(&format!(
        "Driver does not implement stop_select callback (event={fd}, private={private:p})!\n"
    ));
}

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
pub(crate) fn call_driver_start(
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
pub(crate) fn call_driver_output(output: OutputFn, drv_data: DrvData, data: &mut [u8]) {
    // SAFETY: data and its trailing guard byte outlive the call; drv_data came from start.
    unsafe { output(drv_data, data.as_mut_ptr().cast(), data.len()) }
}

/// Invoke the vector output callback with the port locked.
// Port of erts/emulator/beam/io.c (call_driver_outputv), OTP-29.1.1.
pub(crate) fn call_driver_outputv(outputv: OutputvFn, drv_data: DrvData, ev: &mut ErlIOVec) {
    // SAFETY: ev, its arrays, and the referenced binaries remain live throughout this call.
    unsafe { outputv(drv_data, ev) }
}

/// Invoke the control callback with the port locked.
// Port of erts/emulator/beam/io.c (call_driver_control), OTP-29.1.1.
#[inline(always)]
pub(crate) fn call_driver_control<'a>(
    port: Port,
    control: ControlFn,
    command: c_uint,
    bufp: *mut c_char,
    size: usize,
    resp_buf: &'a mut [MaybeUninit<u8>; ERL_ONHEAP_BINARY_LIMIT],
) -> Option<ControlReply<'a>> {
    let mut resp_bufp = resp_buf.as_mut_ptr().cast::<c_char>();
    // SAFETY: drv_data belongs to the locked port; `bufp` holds `size` bytes the caller keeps
    // live (a pinned bitstring or its own block) and resp_buf outlives the call.
    let cres = unsafe {
        control(
            port.data(),
            command,
            bufp,
            size,
            &mut resp_bufp,
            resp_buf.len(),
        )
    };
    if cres < 0 {
        return None;
    }
    Some(ControlReply {
        resp_bufp,
        resp_size: cres as usize,
        pre_alloc_buf: resp_buf,
        control_flags: port.control_flags(),
    })
}

/// The returned `resp_bufp` and `resp_size`, tied to the caller's `resp_buf`. When the
/// driver replaces the pointer, the reply owns the driver allocation until it is consumed.
// Port of erts/emulator/beam/io.c (port_control_result_size, write_port_control_result), OTP-29.1.1.
pub(crate) struct ControlReply<'a> {
    resp_bufp: *mut c_char,
    resp_size: usize,
    pre_alloc_buf: &'a [MaybeUninit<u8>; ERL_ONHEAP_BINARY_LIMIT],
    control_flags: i32,
}

impl ControlReply<'_> {
    pub(crate) fn is_null(&self) -> bool {
        self.resp_bufp.is_null()
    }

    pub(crate) fn is_binary(&self) -> bool {
        self.control_flags & PORT_CONTROL_FLAG_BINARY != 0
    }

    fn is_allocated(&self) -> bool {
        !self.is_null() && self.resp_bufp.cast_const() != self.pre_alloc_buf.as_ptr().cast()
    }

    pub(crate) fn len(&self) -> usize {
        if self.is_binary() && self.is_allocated() {
            let dbin = self.resp_bufp.cast::<binary::ErlDrvBinary>();
            // SAFETY: a binary-mode callback that replaces the stack pointer returns
            // an initialized ErlDrvBinary and transfers ownership of its reference.
            unsafe { (*dbin).orig_size as usize }
        } else {
            self.resp_size
        }
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        if self.is_null() {
            return &[];
        }
        let ptr = if self.is_binary() && self.is_allocated() {
            binary::bytes_ptr(self.resp_bufp.cast())
        } else {
            self.resp_bufp.cast()
        };
        // SAFETY: an accepted control callback initialized the returned byte count. The
        // caller's stack buffer or the owned driver allocation stays live for this borrow.
        unsafe { std::slice::from_raw_parts(ptr, self.len()) }
    }

    pub(crate) fn into_driver_binary(mut self) -> arinsal_alloc::raw::OwnedBinaryRef {
        debug_assert!(self.is_binary() && self.is_allocated());
        binary::take_binary(std::mem::replace(&mut self.resp_bufp, ptr::null_mut()).cast())
    }
}

impl Drop for ControlReply<'_> {
    // Inlined, so that a reply in `resp_buf` stays in registers.
    #[inline(always)]
    fn drop(&mut self) {
        if self.is_allocated() {
            free_control_reply(self.resp_bufp, self.is_binary());
        }
    }
}

/// `driver_free_binary(dbin)` or `driver_free(resp_bufp)` of write_port_control_result.
#[inline(never)]
fn free_control_reply(resp_bufp: *mut c_char, is_binary: bool) {
    if is_binary {
        binary::free_binary(resp_bufp.cast());
    } else {
        binary::free(resp_bufp.cast());
    }
}

/// Invoke the external-term call callback with the port locked.
// Port of erts/emulator/beam/io.c (call_driver_call), OTP-29.1.1.
pub(crate) fn call_driver_call(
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

/// Append the Unix suffix and open under the driver list lock.
pub(crate) fn dl_open(_list: &mut io::DriverListWrite, path: &[u8], handle: &mut usize) -> i32 {
    let mut dl_handle = ptr::null_mut();
    // SAFETY: the driver list write lock serializes access to the error table.
    let status = unsafe { ddll::erts_sys_ddll_open(path, &mut dl_handle, None) };
    *handle = dl_handle.expose_provenance();
    status
}

/// Look up a driver symbol under the driver list lock.
pub(crate) fn dl_sym(
    _list: &mut io::DriverListWrite,
    handle: usize,
    name: &CStr,
    function: &mut *mut c_void,
) -> i32 {
    // SAFETY: the handle is live and the driver list write lock serializes the error table.
    unsafe {
        ddll::erts_sys_ddll_sym2(
            ptr::with_exposed_provenance_mut(handle),
            name,
            function,
            None,
        )
    }
}

/// Close a driver library under the driver list lock.
pub(crate) fn dl_close(list: &mut io::DriverListWrite, handle: usize) -> i32 {
    // SAFETY: the driver no longer runs, and the driver list lock serializes the error table.
    unsafe {
        ddll::erts_sys_ddll_close2(
            ptr::with_exposed_provenance_mut(handle),
            None,
            Some(&list.lock),
        )
    }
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
    // SAFETY: the driver init symbol has the Unix init signature and the handle is live.
    let entry_ptr = unsafe { ddll::erts_sys_ddll_call_init(init) }.cast::<ErlDrvEntry>();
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
