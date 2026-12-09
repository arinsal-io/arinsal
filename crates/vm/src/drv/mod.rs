//! Linked-in driver host: loads OTP 29 `erl_driver.h` drivers and runs their callbacks.
//!
//! [`Driver::load`] is `do_load_driver_entry` (erl_bif_ddll.c) plus `init_driver`
//! (io.c). A [`Port`] is the driver side of one port: `start`, `output`/`outputv`,
//! `control`, `call` and `stop`. Message delivery, exits and scheduling call
//! `crate::port::io` directly, as io.c does. [`io`] owns the driver list.
//!
//! The final executable must link this crate, call [`ensure_exports`], and export
//! its symbols (`-Wl,-export_dynamic` on macOS, `-rdynamic` on Linux).
// Port of erts/emulator/beam/io.c, OTP-29.1.1.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

#[macro_use]
mod export_macro;
pub mod api;
pub(crate) mod binary;
pub mod check_io;
mod erl_async;
mod exports;
mod exports_lib;
mod ext;
pub mod halt;
pub mod io;
mod linebuf;
mod native;
pub(crate) use mem::{drv_data_alloc, drv_data_free, drv_data_mut};
pub(crate) use native::{
    control_bytes, ctl_reply, drvport2port, event_fd, output_bytes, outputv_ev,
};
pub mod port_task;
pub mod ports;
mod ram_file_drv;
mod raw;
pub mod sched_stat;
mod select;
mod task;

pub(crate) use erl_async::erts_async_max_threads;
pub use erl_async::{
    AsyncReadyClean, ERTS_DEFAULT_NO_ASYNC_THREADS, ERTS_MAX_NO_OF_ASYNC_THREADS,
    erts_async_ready_clean, erts_check_async_ready, erts_exit_flush_async,
    erts_get_async_ready_queue, erts_init_async, set_async_thread_stack_size, set_async_threads,
};
pub(crate) mod mem;
pub mod termspec;
mod threads;

use arinsal_drv::erl_io_queue::ErtsIOQueue;
use arinsal_drv::{errno_id, thr_queue};
pub use msacc::raw::erts_msacc_init_thread;
mod msacc {
    pub(super) mod raw;
}

/// Initialize OTP's Darwin main-thread callback pipes before starting the VM worker.
#[cfg(target_os = "macos")]
pub fn darwin_main_thread_init() -> Result<(), i32> {
    threads::darwin_main_thread_init()
}

/// Park the process main thread and execute callbacks submitted by drivers.
#[cfg(target_os = "macos")]
pub fn darwin_main_thread_park() -> ! {
    threads::darwin_main_thread_park();
}

/// Layout constants generated from the installed `erl_driver.h`.
#[allow(non_upper_case_globals, dead_code)]
pub mod layout {
    include!(concat!(env!("OUT_DIR"), "/drv_layout.rs"));
}

use ports::raw::PortLocked;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::mem::offset_of;
use std::sync::atomic::{AtomicI32, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

pub use binary::ErlDrvBinary;
pub use ext::{BUSY_MSGQ_DISABLED, ErlDrvMonitor, InitAck};
pub(crate) use ext::{BUSY_MSGQ_LIM_MAX, BUSY_MSGQ_LIM_MIN};
use linebuf::LineBuf;
pub use native::{SELECT_READ, SELECT_USE, SELECT_USE_NO_CALLBACK, SELECT_WRITE};
pub(crate) use select::{ErtsResource, nif_select};
pub(crate) use threads::PdlRef;

// Port of erts/emulator/beam/global.h:172-181 (ERL_DE_* load error codes), OTP-29.1.1.
/// No error.
pub const ERL_DE_NO_ERROR: i32 = 0;
/// No `driver_init` in the library.
pub const ERL_DE_LOAD_ERROR_NO_INIT: i32 = -1;
/// `driver_init` returned NULL or the entry's `init` failed.
pub const ERL_DE_LOAD_ERROR_FAILED_INIT: i32 = -2;
/// Entry name differs from the requested name.
pub const ERL_DE_LOAD_ERROR_BAD_NAME: i32 = -3;
/// Entry name too long.
pub const ERL_DE_LOAD_ERROR_NAME_TO_LONG: i32 = -4;
/// Entry built for an unsupported `erl_driver.h`.
pub const ERL_DE_LOAD_ERROR_INCORRECT_VERSION: i32 = -5;
/// No dynamic loading on this platform.
pub const ERL_DE_ERROR_NO_DDLL_FUNCTIONALITY: i32 = -6;
/// Unspecified error.
pub const ERL_DE_ERROR_UNSPECIFIED: i32 = -7;
/// Symbol lookup failed.
pub const ERL_DE_LOOKUP_ERROR_NOT_FOUND: i32 = -8;
/// First code of the `dlerror` string table.
pub const ERL_DE_DYNAMIC_ERROR_OFFSET: i32 = -10;

/// `PORT_CONTROL_FLAG_BINARY`.
pub const PORT_CONTROL_FLAG_BINARY: i32 = layout::PORT_CONTROL_FLAG_BINARY as i32;
const ERL_DRV_FLAG_USE_PORT_LOCKING: i32 = layout::ERL_DRV_FLAG_USE_PORT_LOCKING as i32;
/// `ERL_DRV_FLAG_NO_BUSY_MSGQ` (erl_driver.h).
pub(crate) const ERL_DRV_FLAG_NO_BUSY_MSGQ: i32 = 1 << 2;
const DRIVER_CALL_KEEP_BUFFER: c_uint = layout::DRIVER_CALL_KEEP_BUFFER as c_uint;
/// `ERL_ONHEAP_BINARY_LIMIT` (erl_bits.h): binaries above it are reference counted.
pub const ERL_ONHEAP_BINARY_LIMIT: usize = 64;
// Port of erts/emulator/beam/io.c:106-107, OTP-29.1.1.
/// `ERL_SMALL_IO_BIN_LIMIT` (io.c): binaries below it are packed into the copy binary.
pub const ERL_SMALL_IO_BIN_LIMIT: usize = 4 * ERL_ONHEAP_BINARY_LIMIT;
/// `SMALL_WRITE_VEC` (io.c): vectors this long or longer are packed.
pub const SMALL_WRITE_VEC: usize = 16;
// Port of erts/emulator/beam/erl_vm.h:53 (CONTEXT_REDS) and erl_port.h:362-366
// (ERTS_PORT_REDS_*), OTP-29.1.1.
const CONTEXT_REDS: i32 = 4000;
const REDS_EXECUTE: i32 = CONTEXT_REDS / 4;
const CALLBACK_VREDS: i32 = CONTEXT_REDS / 20;
const REDS_TIMEOUT: i32 = CONTEXT_REDS / 100;
const REDS_INPUT: i32 = CONTEXT_REDS / 100;

pub(crate) type DrvData = *mut c_void;
/// `ERL_DRV_ERROR_GENERAL`: what `start` returns when it fails without an errno.
pub(crate) const ERL_DRV_ERROR_GENERAL: DrvData = std::ptr::without_provenance_mut(usize::MAX);
/// `ERL_DRV_ERROR_ERRNO`: `start` failed with `errno`.
pub(crate) const ERL_DRV_ERROR_ERRNO: DrvData = std::ptr::without_provenance_mut(usize::MAX - 1);
pub(crate) type DrvPortPtr = *mut c_void;

// Shared callback signatures: one `unsafe` site per signature instead of one per field.
pub(crate) type InitFn = unsafe extern "C" fn() -> c_int;
type VoidFn = unsafe extern "C" fn();
/// `start` as erts itself compiles `erl_driver.h` (`ERL_SYS_DRV`): the third argument is the
/// `SysDriverOpts*` of `erts_open_driver`, which a loaded driver's two-argument `start` ignores.
pub(crate) type StartFn = unsafe extern "C" fn(DrvPortPtr, *mut c_char, *mut c_void) -> DrvData;
/// `void (*)(void *)`: `stop`, `timeout`, `flush`, `emergency_close`, `async_invoke`.
pub(crate) type DrvFn1 = unsafe extern "C" fn(*mut c_void);
/// `void (*)(void *, void *)`: `ready_input`, `ready_output`, `ready_async`,
/// `process_exit` and `stop_select` (data or event first, one opaque pointer second).
pub(crate) type DrvFn2 = unsafe extern "C" fn(*mut c_void, *mut c_void);
pub(crate) type OutputFn = unsafe extern "C" fn(DrvData, *mut c_char, usize);
pub(crate) type OutputvFn = unsafe extern "C" fn(DrvData, *mut ErlIOVec);
pub(crate) type ControlFn =
    unsafe extern "C" fn(DrvData, c_uint, *mut c_char, usize, *mut *mut c_char, usize) -> isize;
type CallFn = unsafe extern "C" fn(
    DrvData,
    c_uint,
    *mut c_char,
    usize,
    *mut *mut c_char,
    usize,
    *mut c_uint,
) -> isize;

/// `struct erl_drv_entry` from erl_driver.h as erts compiles it (`ERL_SYS_DRV`: `start`
/// takes the `SysDriverOpts*`). Every driver, linked-in or loaded, is one of these.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct ErlDrvEntry {
    pub(crate) init: Option<InitFn>,
    pub(crate) start: Option<StartFn>,
    pub(crate) stop: Option<DrvFn1>,
    pub(crate) output: Option<OutputFn>,
    pub(crate) ready_input: Option<DrvFn2>,
    pub(crate) ready_output: Option<DrvFn2>,
    pub(crate) driver_name: *const c_char,
    pub(crate) finish: Option<VoidFn>,
    pub(crate) handle: *mut c_void,
    pub(crate) control: Option<ControlFn>,
    pub(crate) timeout: Option<DrvFn1>,
    pub(crate) outputv: Option<OutputvFn>,
    pub(crate) ready_async: Option<DrvFn2>,
    pub(crate) flush: Option<DrvFn1>,
    pub(crate) call: Option<CallFn>,
    pub(crate) unused_event_callback: Option<VoidFn>,
    pub(crate) extended_marker: c_int,
    pub(crate) major_version: c_int,
    pub(crate) minor_version: c_int,
    pub(crate) driver_flags: c_int,
    pub(crate) handle2: *mut c_void,
    pub(crate) process_exit: Option<extern "C" fn(DrvData, *mut ErlDrvMonitor)>,
    pub(crate) stop_select: Option<DrvFn2>,
    pub(crate) emergency_close: Option<DrvFn1>,
}

impl ErlDrvEntry {
    /// An entry with every callback NULL and the extended marker and version of this
    /// erl_driver.h, for linked-in drivers to fill in (`ERL_DRV_EXTENDED_MARKER`, ...).
    pub(crate) const EMPTY: Self = Self {
        init: None,
        start: None,
        stop: None,
        output: None,
        ready_input: None,
        ready_output: None,
        driver_name: std::ptr::null(),
        finish: None,
        handle: std::ptr::null_mut(),
        control: None,
        timeout: None,
        outputv: None,
        ready_async: None,
        flush: None,
        call: None,
        unused_event_callback: None,
        extended_marker: layout::ERL_DRV_EXTENDED_MARKER as i32,
        major_version: layout::ERL_DRV_EXTENDED_MAJOR_VERSION as i32,
        minor_version: layout::ERL_DRV_EXTENDED_MINOR_VERSION as i32,
        driver_flags: 0,
        handle2: std::ptr::null_mut(),
        process_exit: None,
        stop_select: None,
        emergency_close: None,
    };
}

const _: () = assert!(size_of::<ErlDrvEntry>() == layout::SIZE_ErlDrvEntry);
const _: () = assert!(offset_of!(ErlDrvEntry, driver_name) == layout::OFF_ErlDrvEntry_driver_name);
const _: () = assert!(offset_of!(ErlDrvEntry, control) == layout::OFF_ErlDrvEntry_control);
const _: () = assert!(offset_of!(ErlDrvEntry, call) == layout::OFF_ErlDrvEntry_call);
const _: () =
    assert!(offset_of!(ErlDrvEntry, extended_marker) == layout::OFF_ErlDrvEntry_extended_marker);
const _: () =
    assert!(offset_of!(ErlDrvEntry, driver_flags) == layout::OFF_ErlDrvEntry_driver_flags);
const _: () =
    assert!(offset_of!(ErlDrvEntry, emergency_close) == layout::OFF_ErlDrvEntry_emergency_close);

pub use arinsal_drv::erl_io_queue::SysIOVec;

/// `ErlIOVec` passed to `outputv`.
#[repr(C)]
pub struct ErlIOVec {
    /// Number of segments.
    pub vsize: c_int,
    /// Total size in bytes.
    pub size: usize,
    /// Segments.
    pub iov: *mut SysIOVec,
    /// Binary owning each segment.
    pub binv: *mut *mut ErlDrvBinary,
}

/// One element of a vector the driver outputs: `binv[i]` and `iov[i]` of io.c
/// deliver_vec_message.
pub struct VecPart<'a> {
    binv: *mut ErlDrvBinary,
    /// `iov[i]`: the bytes, inside the binary when it has one.
    pub bytes: &'a [u8],
}

impl<'a> VecPart<'a> {
    pub(crate) fn new(binv: *mut ErlDrvBinary, bytes: &'a [u8]) -> Self {
        Self { binv, bytes }
    }

    /// `ErlDrvBinary2Binary(binv[i])`, `None` for a NULL entry. Only the refc arm of
    /// deliver_vec_message reads it.
    pub fn binary(&self) -> Option<arinsal_alloc::raw::BinaryView<'a>> {
        (!self.binv.is_null()).then(|| binary::view(self.binv))
    }
}

const _: () = assert!(size_of::<SysIOVec>() == layout::SIZE_SysIOVec);
const _: () = assert!(size_of::<ErlIOVec>() == layout::SIZE_ErlIOVec);
const _: () = assert!(offset_of!(ErlIOVec, binv) == layout::OFF_ErlIOVec_binv);

/// Callbacks of a loaded entry (`erts_driver_t`, io.c:7554 init_driver).
#[derive(Clone, Copy, Default)]
pub(crate) struct Callbacks {
    start: Option<StartFn>,
    stop: Option<DrvFn1>,
    finish: Option<VoidFn>,
    output: Option<OutputFn>,
    outputv: Option<OutputvFn>,
    control: Option<ControlFn>,
    call: Option<CallFn>,
    pub(crate) ready_input: Option<DrvFn2>,
    pub(crate) ready_output: Option<DrvFn2>,
    pub(crate) timeout: Option<DrvFn1>,
    pub(crate) ready_async: Option<DrvFn2>,
    pub(crate) flush: Option<DrvFn1>,
    pub(crate) stop_select: Option<DrvFn2>,
    process_exit: Option<extern "C" fn(DrvData, *mut ErlDrvMonitor)>,
    emergency_close: Option<DrvFn1>,
}

/// `erts_driver_t` (global.h): a linked-in or dynamically loaded driver on `driver_list`,
/// or one of the static drivers of `erts_init_io`. Drivers are allocated by
/// `erts_add_driver_entry` and freed by `remove_driver_entry` or, for a dynamically loaded
/// driver, by `ddll_no_more_references`; ports refer to them through [`io::DriverPtr`].
#[repr(C)]
pub struct Driver {
    name_atom: arinsal_term::Atom,
    /// `next` and `prev`, protected by `erts_driver_list_lock`.
    links: io::ListCell<io::DriverLinks>,
    name: Box<[u8]>,
    flags: i32,
    pub(crate) callbacks: Callbacks,
    handle: Option<io::HandlePtr>,
    /// `drv->lock`: the driver lock of drivers without `ERL_DRV_FLAG_USE_PORT_LOCKING`
    /// (io.c:7567), allocated apart from the driver as `ERTS_ALC_T_DRIVER_LOCK`.
    lock: Option<std::pin::Pin<Box<ports::raw::PortMtx>>>,
    /// Address of the entry (`erts_driver_t.entry`), to match `remove_driver_entry`.
    entry_addr: usize,
}

/// `ErlDrvEntry *de` as `init_driver` and `remove_driver_entry` take it.
pub(crate) type DriverEntry = *const ErlDrvEntry;

// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c:63 (find_errcode), OTP-29.1.1.
fn find_errcode(list: &mut io::DriverListWrite, text: &str) -> i32 {
    ERL_DE_DYNAMIC_ERROR_OFFSET - list.find_errcode(text) as i32
}

fn last_dlerror() -> Option<String> {
    // SAFETY: dlerror returns null or a NUL-terminated thread-local string.
    let text = unsafe { libc::dlerror() };
    (!text.is_null()).then(|| {
        // SAFETY: a non-null result is NUL terminated and valid until the next dl call.
        unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned()
    })
}

/// Port of erts/emulator/beam/erl_bif_ddll.c:1219 (erts_ddll_error) and
/// erl_unix_sys_ddll.c:279 (erts_sys_ddll_error), OTP-29.1.1.
pub fn ddll_error(list: &io::DriverListWrite, code: i32) -> &'static CStr {
    match code {
        ERL_DE_NO_ERROR => c"No error",
        ERL_DE_LOAD_ERROR_NO_INIT => c"No driver init in dynamic library",
        ERL_DE_LOAD_ERROR_FAILED_INIT => c"Driver init failed",
        ERL_DE_LOAD_ERROR_BAD_NAME => c"Bad driver name",
        ERL_DE_LOAD_ERROR_NAME_TO_LONG => c"Driver name to long",
        ERL_DE_LOAD_ERROR_INCORRECT_VERSION => {
            c"Driver compiled with incorrect version of erl_driver.h"
        }
        ERL_DE_ERROR_NO_DDLL_FUNCTIONALITY => c"DDLL functionality not available on this platform",
        ERL_DE_ERROR_UNSPECIFIED => c"Unspecified dynamic library error",
        ERL_DE_LOOKUP_ERROR_NOT_FOUND => c"Symbol not found in dynamic library",
        code if code > ERL_DE_DYNAMIC_ERROR_OFFSET => c"Unspecified error",
        code => list
            .errcode((ERL_DE_DYNAMIC_ERROR_OFFSET - code) as usize)
            .unwrap_or(c"Unknown dlload error"),
    }
}

/// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c:107-148 (erts_sys_ddll_open,
/// erts_sys_ddll_open_noext), OTP-29.1.1. The caller holds `erts_driver_list_lock`.
pub(crate) fn dl_open(list: &mut io::DriverListWrite, full_name: &[u8]) -> Result<usize, i32> {
    let mut dlname = full_name.to_vec();
    dlname.extend_from_slice(b".so");
    let path = CString::new(dlname).map_err(|_| ERL_DE_ERROR_UNSPECIFIED)?;
    last_dlerror();
    // SAFETY: path is NUL terminated; loading runs the library's initialisers.
    let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if !handle.is_null() {
        return Ok(handle as usize);
    }
    let text = last_dlerror().unwrap_or_default();
    let mut shown = text.as_str();
    if let Some(rest) = text.strip_prefix(path.to_string_lossy().as_ref()) {
        let rest = rest.trim_start_matches([':', ' ']);
        if !rest.is_empty() {
            shown = rest;
        }
    }
    Err(find_errcode(list, shown))
}

/// Port of erl_unix_sys_ddll.c (erts_sys_ddll_sym). The caller holds `erts_driver_list_lock`.
pub(crate) fn dl_sym(
    list: &mut io::DriverListWrite,
    handle: usize,
    name: &CStr,
) -> Result<*mut c_void, i32> {
    last_dlerror();
    // SAFETY: handle is a live dlopen handle and name is NUL terminated.
    let sym = unsafe { libc::dlsym(handle as *mut c_void, name.as_ptr()) };
    match last_dlerror() {
        Some(text) => Err(find_errcode(list, &text)),
        None => Ok(sym),
    }
}

/// Port of erl_unix_sys_ddll.c:268 (erts_sys_ddll_close2): `0` or an error code.
pub(crate) fn dl_close(list: &mut io::DriverListWrite, handle: usize) -> i32 {
    last_dlerror();
    // SAFETY: the handle came from dlopen and no code from it runs any more.
    if unsafe { libc::dlclose(handle as *mut c_void) } == 0 {
        return ERL_DE_NO_ERROR;
    }
    find_errcode(list, &last_dlerror().unwrap_or_default())
}

/// Open the library and check its entry: `erts_sys_ddll_open`,
/// `erts_sys_ddll_load_driver_init` and the version and name checks of
/// `do_load_driver_entry`. The library and entry, or the load error code with the library
/// closed again. `path` excludes the `.so` extension.
// Port of erts/emulator/beam/erl_bif_ddll.c:1466 (do_load_driver_entry), OTP-29.1.1.
pub(crate) fn sys_ddll_load(
    list: &mut io::DriverListWrite,
    path: &[u8],
    name: &[u8],
) -> Result<(usize, *const ErlDrvEntry), i32> {
    ensure_exports();
    let handle = dl_open(list, path)?;
    let fail = |list: &mut io::DriverListWrite, code: i32| {
        dl_close(list, handle);
        Err(code)
    };
    // Port of erl_unix_sys_ddll.c:226 (erts_sys_ddll_load_driver_init).
    let init = match dl_sym(list, handle, c"driver_init")
        .or_else(|_| dl_sym(list, handle, c"_driver_init"))
    {
        Ok(init) if !init.is_null() => init,
        _ => return fail(list, ERL_DE_LOAD_ERROR_NO_INIT),
    };
    // SAFETY: `driver_init` has the DRIVER_INIT signature `ErlDrvEntry *(void)`.
    let init: unsafe extern "C" fn() -> *const ErlDrvEntry = unsafe { std::mem::transmute(init) };
    // SAFETY: the library is loaded; driver_init returns static entry data or NULL.
    let entry_ptr = unsafe { init() };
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
    if entry.driver_name.is_null() {
        return fail(list, ERL_DE_LOAD_ERROR_BAD_NAME);
    }
    // SAFETY: driver_name is a NUL-terminated static string of the loaded library.
    let entry_name = unsafe { CStr::from_ptr(entry.driver_name) }.to_bytes();
    if entry_name != name {
        return fail(list, ERL_DE_LOAD_ERROR_BAD_NAME);
    }
    Ok((handle, entry_ptr))
}

impl Driver {
    /// The fields `init_driver` sets from the entry, and the entry's `init` for the
    /// caller to run once the driver is listed. `None` for a C entry that cannot be read.
    // Port of erts/emulator/beam/io.c:7554 (init_driver), OTP-29.1.1.
    pub(crate) fn init_driver(
        de: DriverEntry,
        handle: Option<io::HandlePtr>,
    ) -> Option<(Self, Option<InitFn>)> {
        let entry = mem::deref(de).copied()?;
        let name = mem::cstr(entry.driver_name)?.to_bytes();
        let callbacks = Callbacks {
            start: entry.start,
            stop: entry.stop,
            finish: entry.finish,
            output: entry.output,
            outputv: entry.outputv,
            control: entry.control,
            call: entry.call,
            ready_input: entry.ready_input,
            ready_output: entry.ready_output,
            timeout: entry.timeout,
            ready_async: entry.ready_async,
            flush: entry.flush,
            stop_select: entry.stop_select,
            process_exit: entry.process_exit,
            emergency_close: entry.emergency_close,
        };
        let flags = entry.driver_flags;
        let driver = Self {
            links: io::ListCell::new(io::DriverLinks::default()),
            name_atom: io::driver_name_atom(name),
            name: name.into(),
            flags,
            callbacks,
            handle,
            lock: (flags & ERL_DRV_FLAG_USE_PORT_LOCKING == 0)
                .then(|| Box::pin(ports::raw::PortMtx::new())),
            entry_addr: de as usize,
        };
        Some((driver, entry.init))
    }

    /// The entry's dynamic handle. Linked-in entries have no handle.
    pub fn handle(&self) -> Option<io::HandlePtr> {
        self.handle
    }

    /// Address of the driver's entry, to match `remove_driver_entry`.
    pub fn entry_addr(&self) -> usize {
        self.entry_addr
    }

    /// `drv->name_atom`.
    pub fn name_atom(&self) -> arinsal_term::Atom {
        self.name_atom
    }

    /// Driver name for diagnostics.
    pub fn name(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.name)
    }

    /// The entry's C name for bytewise lookup.
    pub fn name_bytes(&self) -> &[u8] {
        &self.name
    }

    /// `driver_flags` of the entry.
    pub fn flags(&self) -> i32 {
        self.flags
    }
}

/// Exit reason given to `crate::port::io::exit` (`driver_failure_term`, io.c:7191).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExitReason {
    /// `normal`.
    Normal,
    /// An integer reason from `driver_failure`.
    Code(i32),
    /// An atom reason.
    Atom(String),
}

/// Error from the `start` callback (io.c:542 erts_open_driver error types).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    /// `ERL_DRV_ERROR_GENERAL`: `open_port` fails with `einval`.
    General,
    /// `ERL_DRV_ERROR_ERRNO`: `open_port` fails with the errno atom.
    Errno(i32),
    /// `ERL_DRV_ERROR_BADARG`.
    Badarg,
}

/// Result of a `control` callback (io.c:4100 write_port_control_result).
pub enum ControlReply {
    /// NULL result buffer: `[]`.
    Nil,
    /// Byte list.
    List(ControlBytes),
    /// Binary (`PORT_CONTROL_FLAG_BINARY`).
    Binary(ControlBytes),
    /// An `ErlDrvBinary` returned in place of the preallocated buffer.
    DriverBinary(arinsal_alloc::raw::OwnedBinaryRef),
}

/// The reply bytes of a control call, inline up to `ERL_ONHEAP_BINARY_LIMIT` as erts keeps them
/// in the preallocated `default_buf` of `erts_port_control`.
pub type ControlBytes = smallvec::SmallVec<[u8; ERL_ONHEAP_BINARY_LIMIT]>;

// Port state flags (`prt->state`).
// Port of erts/emulator/beam/erl_port.h:317-357 (ERTS_PORT_SFLG_*, ERTS_PORT_SFLGS_*), OTP-29.1.1.

/// `ERTS_PORT_SFLG_CONNECTED`: the port is connected to a process.
pub const SFLG_CONNECTED: u32 = 1 << 0;
/// `ERTS_PORT_SFLG_EXITING`: `erts_deliver_port_exit` is in progress.
pub const SFLG_EXITING: u32 = 1 << 1;
/// `ERTS_PORT_SFLG_DISTRIBUTION`: the port is the controller of a distribution channel.
pub const SFLG_DISTRIBUTION: u32 = 1 << 2;
/// `ERTS_PORT_SFLG_BINARY_IO`.
pub const SFLG_BINARY_IO: u32 = 1 << 3;
/// `ERTS_PORT_SFLG_SOFT_EOF`.
pub const SFLG_SOFT_EOF: u32 = 1 << 4;
/// `ERTS_PORT_SFLG_CLOSING`: the exit was delivered but the driver queue still holds data;
/// the port stays in limbo until the queue is flushed (io.c:3955).
pub const SFLG_CLOSING: u32 = 1 << 5;
/// `ERTS_PORT_SFLG_SEND_CLOSED`: termination must acknowledge a close from the connected process.
pub const SFLG_SEND_CLOSED: u32 = 1 << 6;
/// `ERTS_PORT_SFLG_LINEBUF_IO`.
pub const SFLG_LINEBUF_IO: u32 = 1 << 7;
/// `ERTS_PORT_SFLG_FREE`: the port is terminated; driver lookups of its handle fail while
/// the record lives on (async jobs and the port data lock keep it, as `erts_port_inc_refc`).
pub const SFLG_FREE: u32 = 1 << 8;
/// `ERTS_PORT_SFLG_INITIALIZING`: the port is in the table but `create_port` has not finished.
pub const SFLG_INITIALIZING: u32 = 1 << 9;
/// `ERTS_PORT_SFLG_PORT_SPECIFIC_LOCK`: `prt->lock` is the port's own mutex, not the driver's.
pub const SFLG_PORT_SPECIFIC_LOCK: u32 = 1 << 10;
/// `ERTS_PORT_SFLG_INVALID`: what `erts_portid2status` reports for an id with no port.
pub const SFLG_INVALID: u32 = 1 << 11;
/// `ERTS_PORT_SFLG_HALT`: an orderly halt waits for this port's terminate_port (erl_process.c
/// handle_reap_ports).
pub const SFLG_HALT: u32 = 1 << 12;
/// `ERTS_PORT_SFLG_CHECK_FD_CLEANUP`: `driver_select` deselected a scheduler-pollset fd while
/// its `ready_input` task was executing (erl_check_io.c:1173, erl_port_task.c:595).
pub const SFLG_CHECK_FD_CLEANUP: u32 = 1 << 13;

/// `ERTS_PORT_SFLGS_DEAD`.
pub const SFLGS_DEAD: u32 = SFLG_FREE | SFLG_INITIALIZING;
/// `ERTS_PORT_SFLGS_INVALID_DRIVER_LOOKUP`.
pub const SFLGS_INVALID_DRIVER_LOOKUP: u32 = SFLGS_DEAD | SFLG_INVALID;
/// `ERTS_PORT_SFLGS_INVALID_LOOKUP` for operations that require an open port.
pub const SFLGS_INVALID_LOOKUP: u32 = SFLGS_INVALID_DRIVER_LOOKUP | SFLG_EXITING | SFLG_CLOSING;
/// `ERTS_PORT_SFLGS_INVALID_TRACER_LOOKUP`: a distribution port is never a tracer or profiler.
pub const SFLGS_INVALID_TRACER_LOOKUP: u32 = SFLGS_INVALID_LOOKUP | SFLG_DISTRIBUTION;

/// `Port` (`struct _erl_drv_port`): the one port record, with `ErtsPTabElementCommon` first
/// and the driver fields after it. Ports are allocated in an `Arc` whose count is
/// `common.refc` ([`PortRef`]).
// Port of erts/emulator/beam/erl_port.h:146 (struct _erl_drv_port) and erl_ptab.h:79
// (ErtsPTabElementCommon), OTP-29.1.1.
#[repr(C)]
pub struct Port {
    // --- common (ErtsPTabElementCommon) ---
    /// `prt->common`: `id`, `timer` and `u.alive.started_interval`, laid out as the process
    /// struct's prefix so the table reads both alike. `refc` is unused: the count of a port is
    /// the `Arc` of its [`PortRef`].
    pub(crate) common: arinsal_term::ptab::ErtsPTabElementCommon,
    /// `prt->drv_ptr`, kept alive by the port's DDLL reference until `erts_port_free`.
    driver: io::DriverPtr,
    /// `prt->common.u.alive.reg`, protected by `prt->lock`.
    pub(crate) reg: std::sync::atomic::AtomicPtr<crate::register::RegProc>,
    /// `prt->common.u.release`, used after the port has left the table.
    pub(crate) release: crate::port::PortRelease,
    /// `ERTS_P_LINKS`: an intrusive link tree, including the pending-unlink id on each node.
    pub(crate) links: PortLocked<crate::monitor_link::MonLnkTree<crate::monitor_link::Link>>,
    /// `ERTS_P_LT_MONITORS`: process-origin monitor target halves, in insertion order.
    pub(crate) lt_monitors: PortLocked<crate::proc_create::TargetMonitorList>,
    /// `ERTS_P_MONITORS`: driver monitor origin halves.
    pub(crate) monitors: PortLocked<crate::proc_create::MonitorTree>,
    /// `prt->common.tracee.first_ref`: the tracer references of the port.
    pub(crate) tracee: PortLocked<crate::trace::TracerRefs>,
    /// `ERTS_P_ALL_TRACE_FLAGS(prt)`: the sum of the references' flags, read without a lock.
    pub(crate) trace_flags: std::sync::atomic::AtomicU32,
    // --- Port ---
    /// `prt->sched`: the port's task queues and scheduling flags.
    sched: port_task::PortSched,
    /// `prt->timeout_task`.
    pub(crate) timeout_task: port_task::ErtsPortTaskHandle,
    /// The port's own `erts_mtx_t` when the driver has no driver lock; `prt->lock` is this
    /// or `drv->lock` ([`Port::lock`]).
    lock: Option<std::pin::Pin<Box<ports::raw::PortMtx>>>,
    /// `prt->xports`: newly created ports locked by the current callback.
    xports: ports::raw::XPorts,
    /// `prt->run_queue`, set at creation ([`Port::init_run_queue`]).
    run_queue: ports::PortRunQueue,
    /// Process-table data of the connected process (`prt->connected`).
    connected: AtomicU64,
    /// Caller during a callback (`prt->caller`): the pid data with [`CALLER_SET`], else zero.
    caller: AtomicU64,
    /// `prt->data`: the `port_set_data/2` term, `undefined` until the first store.
    pub(crate) data: crate::port::PortDataCell,
    /// Byte counters observed by `port_info` while the port is locked.
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    /// `prt->ioq`.
    queue: PortLocked<Option<std::pin::Pin<Box<ErtsIOQueue>>>>,
    /// `open_port` name (`prt->name`), initialized by `create_port`.
    name: Box<[u8]>,
    drv_data: AtomicUsize,
    os_pid: AtomicI64,
    state: AtomicU32,
    control_flags: AtomicI32,
    /// `prt->port_data_lock` (a `threads::PortDataLock`), zero when none.
    pdl: AtomicUsize,
    /// `prt->psd` (`ERTS_PRTSD_SCHED_ID`): lazily allocated port-specific data.
    // Port of erts/emulator/beam/erl_port.h:116-123, OTP-29.1.1.
    psd: OnceLock<Box<PortSpecificData>>,
    /// `prt->reds`: reductions used by the running task (`erl_drv_consume_timeslice`).
    reds: AtomicI32,
    /// Rarely used state, allocated on first use: `prt->async_open_port`, `prt->linebuf`,
    /// the driver-monitor tree and the dist entry, which erts keeps as
    /// null pointers until set.
    cold: PortLocked<Option<Box<PortCold>>>,
    /// `bpq->low` and `bpq->high`: erts allocates the busy queue with the port itself.
    msgq_low: AtomicUsize,
    msgq_high: AtomicUsize,
    /// The busy message queue is disabled (`prt->bpq` is NULL).
    bpq_off: std::sync::atomic::AtomicBool,
}

const _: () = {
    assert!(
        std::mem::offset_of!(Driver, name_atom)
            == std::mem::offset_of!(arinsal_erts_process::ErtsDriverHead, name_atom)
    );
    assert!(
        std::mem::offset_of!(Port, common.id)
            == std::mem::offset_of!(arinsal_erts_process::ErtsPortHead, id)
    );
    assert!(
        std::mem::offset_of!(Port, driver)
            == std::mem::offset_of!(arinsal_erts_process::ErtsPortHead, drv_ptr)
    );
    assert!(std::mem::size_of::<io::DriverPtr>() == std::mem::size_of::<*const ()>());
};

/// `ErtsPrtSD`, allocated only when a port-specific value is first set.
// Port of erts/emulator/beam/erl_port.h:116-123, OTP-29.1.1.
struct PortSpecificData {
    data: [AtomicUsize; 3],
}

/// `ERTS_PRTSD_SCHED_ID`.
const PRTSD_SCHED_ID: usize = 0;
/// `ERTS_PRTSD_DIST_ENTRY`.
pub(crate) const PRTSD_DIST_ENTRY: usize = 1;
/// `ERTS_PRTSD_CONN_ID`: the connection id of the entry in `ERTS_PRTSD_DIST_ENTRY`.
pub(crate) const PRTSD_CONN_ID: usize = 2;

impl PortSpecificData {
    fn new() -> Self {
        Self {
            data: std::array::from_fn(|_| AtomicUsize::new(0)),
        }
    }
}

/// A counted reference to a port: one count of `prt->common.refc`
/// (`erts_port_inc_refc` / `erts_port_dec_refc`).
// Port of erts/emulator/beam/erl_port.h (erts_port_inc_refc, erts_port_dec_refc), OTP-29.1.1.
#[derive(Clone)]
pub struct PortRef(Arc<Port>);

impl PortRef {
    /// Take the reference that a newly allocated port starts with.
    pub(crate) fn new(port: Arc<Port>) -> Self {
        Self(port)
    }

    /// A reference that does not keep the port alive.
    pub fn downgrade(&self) -> WeakPortRef {
        WeakPortRef(Arc::downgrade(&self.0))
    }

    /// Hand the count to a raw holder (`erts_port_inc_refc` already done by the caller).
    pub(crate) fn into_raw(self) -> *const Port {
        Arc::into_raw(self.0)
    }

    /// Take back a count handed out by [`PortRef::into_raw`].
    ///
    /// # Safety
    /// `port` must come from `into_raw`, and its count is taken back once.
    pub(crate) unsafe fn from_raw(port: *const Port) -> Self {
        // SAFETY: the caller transfers one count from into_raw.
        Self(unsafe { Arc::from_raw(port) })
    }

    /// Whether both references name the same port.
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        Arc::ptr_eq(&a.0, &b.0)
    }
}

impl std::ops::Deref for PortRef {
    type Target = Port;
    fn deref(&self) -> &Port {
        &self.0
    }
}

/// A [`PortRef`] that does not keep the port alive.
#[derive(Clone)]
pub struct WeakPortRef(Weak<Port>);

impl WeakPortRef {
    /// The port when it is still alive.
    pub fn upgrade(&self) -> Option<PortRef> {
        self.0.upgrade().map(PortRef)
    }

    /// Live references to the port.
    pub fn strong_count(&self) -> usize {
        self.0.strong_count()
    }
}

/// The parts of a [`Port`] most ports never use.
#[derive(Default)]
pub(crate) struct PortCold {
    linebuf: Option<LineBuf>,
    /// `prt->async_open_port`: the `open_port` reference numbers and opener waiting for
    /// `erl_drv_init_ack`.
    pub(crate) async_open: Option<([u32; 3], crate::Pid)>,
}

impl Port {
    /// Runs `f` on the cold state, allocating it first. The caller holds `prt->lock`.
    pub(crate) fn with_cold<R>(&self, f: impl FnOnce(&mut PortCold) -> R) -> R {
        self.cold
            .with(self, |cold| f(cold.get_or_insert_with(Default::default)))
    }

    /// Runs `f` on the cold state when it exists. The caller holds `prt->lock`.
    pub(crate) fn peek_cold<R>(&self, f: impl FnOnce(&mut PortCold) -> R) -> Option<R> {
        self.cold.with(self, |cold| cold.as_deref_mut().map(f))
    }

    /// `erts_prtsd_get(prt, ix)`: a port-specific data word, read without the port lock.
    // Port of erts/emulator/beam/erl_port.h (erts_prtsd_get), OTP-29.1.1.
    pub(crate) fn prtsd_get(&self, ix: usize) -> usize {
        self.psd
            .get()
            .map_or(0, |psd| psd.data[ix].load(Ordering::Acquire))
    }

    /// `erts_prtsd_set(prt, ix, data)`: the previous word. The caller holds `prt->lock`.
    // Port of erts/emulator/beam/erl_port.h (erts_prtsd_set), OTP-29.1.1.
    pub(crate) fn prtsd_set(&self, ix: usize, data: usize) -> usize {
        if data == 0 && self.psd.get().is_none() {
            return 0;
        }
        self.psd
            .get_or_init(|| Box::new(PortSpecificData::new()))
            .data[ix]
            .swap(data, Ordering::AcqRel)
    }

    /// The busy message queue limits (`prt->bpq` limits): the defaults until set.
    fn msgq_limits(&self) -> ext::MsgqLimits {
        ext::MsgqLimits {
            low: self.msgq_low.load(Ordering::Acquire),
            high: self.msgq_high.load(Ordering::Acquire),
            enabled: !self.bpq_off.load(Ordering::Acquire),
        }
    }
}

/// Set in `Port::caller` while a callback has a caller (pid data 0 is a valid pid).
const CALLER_SET: u64 = 1 << 63;

/// Live port for a driver-side handle (`erts_drvport2port`).
pub(crate) fn port_of(handle: DrvPortPtr) -> Option<PortRef> {
    // erl_port.h (ERTS_ErlDrvPort2Port): the calling driver holds the port or a PDL
    // while it uses this handle. -1 is ERTS_INVALID_ERL_DRV_PORT.
    if handle as isize == -1 {
        return None;
    }
    let port = mem::deref::<Port>(handle.cast())?;
    port.is_valid().then(|| port.arc())
}

impl Port {
    /// A port of `driver`, connected to `owner` and linked with it when
    /// `linked` (`open_port` and `driver_create_port`; `erts_open_driver` links nobody);
    /// [`Port::start`] runs the driver.
    // Port of erts/emulator/beam/io.c:352 (create_port, the allocation and field init),
    // OTP-29.1.1.
    pub(crate) fn new(
        driver: io::DriverPtr,
        name: Box<[u8]>,
        owner: crate::Pid,
        linked: bool,
    ) -> Self {
        // io.c:381-390 (create_port): a driver lock is shared, else the port gets its own.
        let lock = driver
            .lock
            .is_none()
            .then(|| Box::pin(ports::raw::PortMtx::new()));
        Port {
            common: arinsal_term::ptab::ErtsPTabElementCommon {
                id: AtomicU64::new(arinsal_term::Term::NON_VALUE.tagged_word()),
                refc: std::sync::atomic::AtomicUsize::new(0),
                timer: AtomicU64::new(crate::erl_process::PTMR_NONE),
                started_interval: AtomicU64::new(0),
            },
            reg: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            release: crate::port::PortRelease::default(),
            links: PortLocked::new({
                // erl_bif_port.c:100 and io.c:838: the port's half of the owner link.
                let mut links = crate::proc_create::LinkTree::default();
                if linked {
                    links.insert(crate::proc_create::port_peer_link(owner));
                }
                links
            }),
            lt_monitors: PortLocked::default(),
            monitors: PortLocked::default(),
            tracee: PortLocked::default(),
            trace_flags: std::sync::atomic::AtomicU32::new(0),
            sched: port_task::PortSched::default(),
            timeout_task: port_task::ErtsPortTaskHandle::new(),
            lock,
            xports: ports::raw::XPorts::default(),
            run_queue: ports::PortRunQueue::default(),
            connected: AtomicU64::new(owner.data()),
            caller: AtomicU64::new(0),
            data: crate::port::PortDataCell::new(crate::port::PORT_DATA_UNDEFINED),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            queue: PortLocked::new(None),
            name,
            driver,
            drv_data: AtomicUsize::new(0),
            os_pid: AtomicI64::new(-1),
            // io.c:284 (port_init_instr): a port enters the table INITIALIZING.
            state: AtomicU32::new(SFLG_INITIALIZING),
            control_flags: AtomicI32::new(0),
            pdl: AtomicUsize::new(0),
            psd: OnceLock::new(),
            reds: AtomicI32::new(0),
            cold: PortLocked::new(None),
            msgq_low: AtomicUsize::new(ext::MSGQ_LIMITS_DEFAULT.low),
            msgq_high: AtomicUsize::new(ext::MSGQ_LIMITS_DEFAULT.high),
            // io.c:317-321 (create_port): a driver with ERL_DRV_FLAG_NO_BUSY_MSGQ gets no busy
            // port queue (`prt->sched.taskq.bpq` stays NULL).
            bpq_off: std::sync::atomic::AtomicBool::new(
                driver.flags() & ERL_DRV_FLAG_NO_BUSY_MSGQ != 0,
            ),
        }
    }

    /// A reference to this port that does not keep it alive.
    pub fn weak(&self) -> WeakPortRef {
        self.arc().downgrade()
    }

    /// The `open_port` name (`prt->name`).
    pub fn command_name(&self) -> &[u8] {
        &self.name
    }

    /// Port of erl_port.h (ERTS_PORT_GET_CONNECTED), OTP-29.1.1.
    pub fn connected(&self) -> u64 {
        self.connected.load(Ordering::Relaxed)
    }

    /// Port of erl_port.h (ERTS_PORT_SET_CONNECTED), OTP-29.1.1.
    pub fn set_connected(&self, connected: u64) {
        self.connected.store(connected, Ordering::Release);
    }

    /// `prt->common.id`.
    pub fn id(&self) -> arinsal_term::Term {
        ports::raw::port_id(self)
    }

    /// Assign `prt->common.id` before publication in `erts_port`.
    // Port of erts/emulator/beam/io.c (insert_port_struct), OTP-29.1.1.
    pub(crate) fn init_id(&self, id: arinsal_term::Term) {
        self.common.id.store(id.tagged_word(), Ordering::Relaxed);
    }

    /// Account driver output to the connected process while holding the port lock:
    /// `prt->bytes_in` and the scheduler's `esdp->io.in`.
    // Port of erts/emulator/beam/io.c (driver_output2, driver_output_binary, driver_outputv),
    // OTP-29.1.1.
    fn add_bytes_in(&self, count: usize) {
        let total = self.bytes_in.load(Ordering::Relaxed);
        self.bytes_in
            .store(total.wrapping_add(count as u64), Ordering::Relaxed);
        crate::port::io::erts_io_bytes_in(count);
    }

    /// Account command data sent to the driver while holding the port lock:
    /// `prt->bytes_out` and the scheduler's `esdp->io.out`.
    // Port of erts/emulator/beam/io.c (call_driver_output, call_driver_outputv), OTP-29.1.1.
    fn add_bytes_out(&self, count: usize) {
        let total = self.bytes_out.load(Ordering::Relaxed);
        self.bytes_out
            .store(total.wrapping_add(count as u64), Ordering::Relaxed);
        crate::port::io::erts_io_bytes_out(count);
    }

    /// `prt->bytes_in` as read by `port_info` under the port lock.
    pub fn bytes_in(&self) -> u64 {
        self.bytes_in.load(Ordering::Relaxed)
    }

    /// `prt->bytes_out` as read by `port_info` under the port lock.
    pub fn bytes_out(&self) -> u64 {
        self.bytes_out.load(Ordering::Relaxed)
    }

    /// `erts_atomic32_read_bor_nob(&prt->state, ERTS_PORT_SFLG_CHECK_FD_CLEANUP)`
    /// (erl_check_io.c:1173).
    pub(crate) fn set_check_fd_cleanup(&self) {
        self.state
            .fetch_or(SFLG_CHECK_FD_CLEANUP, Ordering::Relaxed);
    }

    /// Check and clear `ERTS_PORT_SFLG_CHECK_FD_CLEANUP` (erl_port_task.c:595-598).
    pub(crate) fn check_fd_cleanup_flag(&self) -> bool {
        self.state.load(Ordering::Relaxed) & SFLG_CHECK_FD_CLEANUP != 0
    }

    pub(crate) fn clear_check_fd_cleanup(&self) {
        self.state
            .fetch_and(!SFLG_CHECK_FD_CLEANUP, Ordering::Relaxed);
    }

    /// Consume the pending close acknowledgement before termination removes the port.
    // Port of erts/emulator/beam/io.c (terminate_port), OTP-29.1.1.
    pub fn take_send_closed(&self) -> bool {
        self.state.fetch_and(!SFLG_SEND_CLOSED, Ordering::Relaxed) & SFLG_SEND_CLOSED != 0
    }

    /// `internal_port_number(prt->common.id)`, as `#Port<0.N>` prints it.
    // Port of erts/emulator/beam/erl_node_container_utils.h:205 (internal_port_number),
    // OTP-29.1.1.
    pub fn number(&self) -> u64 {
        crate::port::internal_port_data(self.id())
    }

    /// The port's driver.
    pub fn driver(&self) -> &Driver {
        &self.driver
    }

    /// `prt->drv_ptr`.
    pub fn drv_ptr(&self) -> io::DriverPtr {
        self.driver
    }

    /// Pointer to this port's `ErtsPortHead` prefix for `esdp->current_port`.
    // Port of erts/emulator/beam/erl_process.h:705 (`ErtsSchedulerData_.current_port`), OTP-29.1.1.
    #[inline(always)]
    pub fn as_port_head(&self) -> *const arinsal_erts_process::ErtsPortHead {
        std::ptr::from_ref(self).cast()
    }

    /// Caller during a callback as pid data, zero otherwise (`prt->caller`).
    pub fn caller(&self) -> u64 {
        self.caller_data().unwrap_or(0)
    }

    /// Pid data of the caller during a callback.
    pub(crate) fn caller_data(&self) -> Option<u64> {
        let caller = self.caller.load(Ordering::Acquire);
        (caller & CALLER_SET != 0).then_some(caller & !CALLER_SET)
    }

    fn set_caller(&self, caller: u64) {
        self.caller.store(caller | CALLER_SET, Ordering::Release);
    }

    /// `prt->caller = NIL`.
    pub(crate) fn clear_caller(&self) {
        self.caller.store(0, Ordering::Release);
    }

    /// Whether the port is closing (`ERTS_PORT_SFLG_CLOSING`).
    pub(crate) fn closing(&self) -> bool {
        self.state.load(Ordering::Acquire) & SFLG_CLOSING != 0
    }

    /// `prt->control_flags`.
    pub fn control_flags(&self) -> i32 {
        self.control_flags.load(Ordering::Acquire)
    }

    /// Port of erl_port.h (ERTS_Port2ErlDrvPort), OTP-29.1.1.
    pub(crate) fn handle(&self) -> DrvPortPtr {
        std::ptr::from_ref(self).cast_mut().cast()
    }

    /// Not yet terminated (`!ERTS_PORT_SFLGS_INVALID_DRIVER_LOOKUP`).
    pub(crate) fn is_valid(&self) -> bool {
        self.state.load(Ordering::Acquire) & SFLGS_INVALID_DRIVER_LOOKUP == 0
    }

    fn data(&self) -> DrvData {
        self.drv_data.load(Ordering::Acquire) as DrvData
    }

    /// Run `f` with the port lock held: a port signal (monitor, link) takes effect after
    /// the callback that currently owns the port finishes, like erts port signals.
    pub fn serialized<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guard = self.guard();
        f()
    }

    // Port of erts/emulator/beam/erl_port.h (erts_port_lock), OTP-29.1.1.
    pub(crate) fn guard(&self) -> ports::raw::PortLockGuard<'_> {
        self.lock().lock()
    }

    /// `prt->lock`: the driver lock, or the port's own lock (io.c create_port).
    pub(crate) fn lock(&self) -> std::pin::Pin<&ports::raw::PortMtx> {
        self.lock
            .as_ref()
            .or(self.driver.lock.as_ref())
            .expect("port or driver lock")
            .as_ref()
    }

    /// Port of erl_port_task.c:1282 (erl_drv_consume_timeslice): `true` when the task
    /// has used up its slice.
    pub(crate) fn consume_timeslice(&self, percent: c_int) -> bool {
        let percent = percent.clamp(1, 100);
        let used = percent * ((CONTEXT_REDS + 99) / 100);
        let total = self.reds.fetch_add(used, Ordering::AcqRel) + used;
        if total < CONTEXT_REDS {
            return false;
        }
        self.reds.store(CONTEXT_REDS, Ordering::Release);
        true
    }

    /// State accepted by `erts_port_lookup` with `ERTS_PORT_SFLGS_DEAD`.
    pub fn live(&self) -> bool {
        self.valid_state(SFLGS_DEAD)
    }

    /// `!ERTS_PORT_SFLGS_INVALID_LOOKUP`, for operations from Erlang processes.
    pub fn accepts_signals(&self) -> bool {
        self.valid_state(SFLGS_INVALID_LOOKUP)
    }

    /// Whether none of the caller's invalid lookup flags is set.
    pub fn valid_state(&self, invalid_state: u32) -> bool {
        self.port_state() & invalid_state == 0
    }

    /// `erts_atomic32_read_acqb(&prt->state)`.
    pub(crate) fn port_state(&self) -> u32 {
        self.state.load(Ordering::Acquire)
    }

    /// `erts_atomic32_read_bor_mb(&prt->state, flags)`: the state before.
    pub(crate) fn port_state_read_bor_mb(&self, flags: u32) -> u32 {
        self.state.fetch_or(flags, Ordering::SeqCst)
    }

    /// The tail of `create_port`: the port leaves `ERTS_PORT_SFLG_INITIALIZING` once it is in
    /// the table, still locked by its creator, before the driver's `start` runs.
    // Port of erts/emulator/beam/io.c:300, :349 and :452 (create_port), OTP-29.1.1.
    pub(crate) fn create_port_state(&self) {
        let mut state = SFLG_CONNECTED;
        if self.lock.is_some() {
            state |= SFLG_PORT_SPECIFIC_LOCK;
        }
        self.state.store(state, Ordering::Release);
    }

    /// `erts_atomic32_read_bor_nob(&prt->state, ERTS_PORT_SFLG_DISTRIBUTION)` (setnode_3), or
    /// `read_band` with its complement (setnode_3 failure, erts_deliver_port_exit).
    // Port of erts/emulator/beam/dist.c:5297, :5316 and io.c:3918, OTP-29.1.1.
    pub(crate) fn set_distribution(&self, on: bool) {
        if on {
            self.state.fetch_or(SFLG_DISTRIBUTION, Ordering::Relaxed);
        } else {
            self.state.fetch_and(!SFLG_DISTRIBUTION, Ordering::Release);
        }
    }

    /// Port of io.c:542 (erts_open_driver, the `start` call under the port lock): `opts` is
    /// the `SysDriverOpts*` handed to `(*driver->start)(port, name, opts)`.
    pub fn start(&self, caller: u64, opts: *mut c_void) -> Result<(), StartError> {
        let command = self.command_name();
        let c_command = CString::new(command).map_err(|_| StartError::Badarg)?;
        let mut command = c_command.into_bytes_with_nul();
        let Some(start) = self.driver.callbacks.start else {
            return Ok(());
        };
        self.set_caller(caller);
        // SAFETY: the command buffer is NUL terminated and outlives the call; the
        // handle stays registered while the port exists; `opts` is what the opener passed.
        let data = unsafe { start(self.handle(), command.as_mut_ptr().cast(), opts) };
        // erts saves errno right after `start` for ERL_DRV_ERROR_ERRNO.
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        self.clear_caller();
        self.erts_port_handle_xports();
        match data as isize {
            -1 => Err(StartError::General),
            -2 => Err(StartError::Errno(errno)),
            -3 => Err(StartError::Badarg),
            _ => {
                self.drv_data.store(data as usize, Ordering::Release);
                Ok(())
            }
        }
    }

    /// `port->drv_ptr->emergency_close((ErlDrvData) port->drv_data)` of
    /// erts_emergency_close_ports, for a port that is alive or undead.
    // Port of erts/emulator/beam/io.c:7785 (erts_emergency_close_ports), OTP-29.1.1.
    pub(crate) fn emergency_close(&self) {
        if self.state.load(Ordering::Relaxed) & SFLGS_INVALID_DRIVER_LOOKUP != 0 {
            return;
        }
        if let Some(emergency_close) = self.driver.callbacks.emergency_close {
            // SAFETY: `drv_data` came from `start` and the port has not terminated.
            unsafe { emergency_close(self.data()) };
        }
    }

    /// Clean up a port whose `start` failed before `kill_port` (io.c:747).
    pub fn cleanup_failed_start(&self) {
        crate::erl_process::timer::erts_cancel_port_timer(self);
        self.cleanup_io();
    }

    /// `erts_link_tree_insert(&ERTS_P_LINKS(port), port_lnk)`: the port's half of its opener's
    /// link, under the port lock the opener holds.
    // Port of erts/emulator/beam/erl_bif_port.c:100 (erts_internal_open_port_2), OTP-29.1.1.
    pub(crate) fn add_owner_link(&self, owner: crate::Pid) {
        self.links.with(self, |links| {
            links.insert(crate::proc_create::port_peer_link(owner))
        });
    }

    /// `prt->linebuf = allocate_linebuf(size)` when the port has none; whether it was allocated.
    // Port of erts/emulator/beam/erl_bif_port.c:1136 (open_port), OTP-29.1.1.
    pub(crate) fn allocate_linebuf(&self, size: usize) -> bool {
        self.with_cold(|cold| {
            let absent = cold.linebuf.is_none();
            if absent {
                cold.linebuf = Some(LineBuf::new(size));
            }
            absent
        })
    }

    /// `erts_atomic32_read_bor_relb(&prt->state, flags)`.
    pub(crate) fn port_state_read_bor_relb(&self, flags: u32) -> u32 {
        self.state.fetch_or(flags, Ordering::Release)
    }

    /// `sizeof(LineBuf) + prt->linebuf->ovsiz` when `{line, N}` is active, else 0.
    // Port of erts/emulator/beam/erl_bif_info.c:3840-3841 (erts_bld_port_info), OTP-29.1.1.
    pub(crate) fn linebuf_memory(&self) -> u64 {
        self.peek_cold(|cold| cold.linebuf.as_ref().map_or(0, LineBuf::memory_bytes))
            .unwrap_or(0)
    }

    /// Run `output` with the port lock held. The caller checked the port state
    /// (port_sig_output / try_imm_drv_call); the callback runs unconditionally.
    ///
    /// Port of erts/emulator/beam/io.c:1468 (call_driver_output), OTP-29.1.1.
    pub fn output(&self, data: &mut [u8], caller: u64) {
        let size = data.len();
        self.set_caller(caller);
        self.call_output(data);
        self.clear_caller();
        self.add_bytes_out(size);
    }

    /// Hand `data` to the `output` callback of a port the caller has locked, with no calling
    /// process.
    // Port of erts/emulator/beam/io.c (erts_raw_port_command), OTP-29.1.1.
    pub(crate) fn erts_raw_port_command(&self, data: &mut [u8]) {
        self.clear_caller();
        self.call_output(data);
    }

    /// `(*prt->drv_ptr->output)(prt->drv_data, data, size)`. `data` is followed by the one
    /// guard byte the callback's buffer has.
    pub(crate) fn call_output(&self, data: &mut [u8]) {
        let size = data.len();
        if let Some(output) = self.driver.callbacks.output {
            // SAFETY: the buffer (with 1 guard byte) outlives the call; drv_data came from start.
            unsafe { output(self.data(), data.as_mut_ptr().cast(), size) };
        }
    }

    /// Run `outputv` with the port lock held. The caller checked the port state
    /// (port_sig_outputv / try_imm_drv_call); the callback runs unconditionally.
    ///
    /// Port of erts/emulator/beam/io.c:1354 (call_driver_outputv), OTP-29.1.1.
    pub fn outputv(&self, ev: &mut ErlIOVec, caller: u64) {
        let size = ev.size;
        self.set_caller(caller);
        self.call_outputv(ev);
        self.clear_caller();
        self.add_bytes_out(size);
    }

    /// `(*prt->drv_ptr->outputv)(prt->drv_data, ev)`.
    pub(crate) fn call_outputv(&self, ev: &mut ErlIOVec) {
        if let Some(outputv) = self.driver.callbacks.outputv {
            // SAFETY: `ev`, its `iov`/`binv` arrays, `cbin`, and all referenced binaries outlive
            // the call; `drv_data` came from `start`.
            unsafe { outputv(self.data(), ev) };
        }
    }

    /// Port of io.c:4018 (call_driver_control) and io.c:4268 (erts_port_control).
    /// The caller holds the port lock. `None` is `badarg`.
    pub fn control(&self, command: u32, data: &[u8], caller: u64) -> Option<ControlReply> {
        let control = self.driver.callbacks.control?;
        let mut input = data.to_vec();
        let mut resp_buf = [0u8; ERL_ONHEAP_BINARY_LIMIT];
        let pre: *mut c_char = resp_buf.as_mut_ptr().cast();
        let mut rbuf = pre;
        self.set_caller(caller);
        // SAFETY: input and the preallocated reply buffer outlive the call.
        let cres = unsafe {
            control(
                self.data(),
                command,
                input.as_mut_ptr().cast(),
                input.len(),
                &mut rbuf,
                resp_buf.len(),
            )
        };
        self.clear_caller();
        if cres < 0 {
            return None;
        }
        let size = cres as usize;
        if rbuf.is_null() {
            return Some(ControlReply::Nil);
        }
        // Port of io.c:4100 (write_port_control_result).
        let reply = if self.control_flags() & PORT_CONTROL_FLAG_BINARY != 0 {
            if rbuf == pre {
                ControlReply::Binary(ControlBytes::from_slice(
                    &resp_buf[..size.min(resp_buf.len())],
                ))
            } else {
                ControlReply::DriverBinary(binary::take_binary(rbuf.cast()))
            }
        } else if rbuf == pre {
            ControlReply::List(ControlBytes::from_slice(
                &resp_buf[..size.min(resp_buf.len())],
            ))
        } else {
            // SAFETY: the driver returned a driver_alloc buffer of at least cres bytes.
            let bytes = unsafe { std::slice::from_raw_parts(rbuf.cast::<u8>(), size) }.to_vec();
            binary::free(rbuf.cast());
            ControlReply::List(bytes.into())
        };
        Some(reply)
    }

    /// Port of io.c:4460 (call_driver_call). The caller holds the port lock and runs
    /// the driver callback epilogue. The argument and reply use external term format.
    /// `None` is `badarg`.
    pub fn call(&self, command: u32, data: &[u8], caller: u64) -> Option<Vec<u8>> {
        let call = self.driver.callbacks.call?;
        let mut input = data.to_vec();
        let mut resp_buf = [0u8; 255];
        let pre: *mut c_char = resp_buf.as_mut_ptr().cast();
        let mut rbuf = pre;
        let mut ret_flags: c_uint = 0;
        self.set_caller(caller);
        // SAFETY: input and the preallocated reply buffer outlive the call.
        let cres = unsafe {
            call(
                self.data(),
                command,
                input.as_mut_ptr().cast(),
                input.len(),
                &mut rbuf,
                resp_buf.len(),
                &mut ret_flags,
            )
        };
        self.clear_caller();
        let reply = if cres <= 0 || rbuf.is_null() {
            None
        } else if rbuf == pre {
            Some(resp_buf[..(cres as usize).min(resp_buf.len())].to_vec())
        } else {
            // SAFETY: the driver returned a buffer of at least cres bytes.
            Some(unsafe { std::slice::from_raw_parts(rbuf.cast::<u8>(), cres as usize) }.to_vec())
        };
        if rbuf != pre && !rbuf.is_null() && ret_flags & DRIVER_CALL_KEEP_BUFFER == 0 {
            binary::free(rbuf.cast());
        }
        reply.filter(|bytes| bytes.first() == Some(&131))
    }

    /// Port of io.c:3725 (terminate_port): cancel the timer before the driver's stop callback.
    pub fn stop(&self) {
        if self.common.timer.load(Ordering::Relaxed) != crate::erl_process::PTMR_NONE {
            crate::erl_process::timer::erts_cancel_port_timer(self);
        }
        debug_assert!(self.live());
        if let Some(stop) = self.driver.callbacks.stop {
            // SAFETY: drv_data came from start and stop runs once.
            unsafe { stop(self.data()) };
        }
        self.erts_port_handle_xports();
    }

    /// Whether this port has been counted by `handle_reap_ports`.
    pub fn is_halting(&self) -> bool {
        self.state.load(Ordering::Relaxed) & SFLG_HALT != 0
    }

    /// Check whether `handle_reap_ports` needs to lock this port.
    // Port of erts/emulator/beam/erl_process.c:2537 (handle_reap_ports, the port loop body),
    // OTP-29.1.1.
    pub fn can_reap(&self) -> bool {
        self.state.load(Ordering::Acquire) & (SFLGS_DEAD | SFLG_HALT) == 0
    }

    /// Under the port lock, recheck the state, set `ERTS_PORT_SFLG_HALT` and count the port.
    /// Returns whether to deliver `killed` while still holding the lock.
    // Port of erts/emulator/beam/erl_process.c:2563-2576 (handle_reap_ports), OTP-29.1.1.
    pub fn set_halt(&self) -> bool {
        let state = self.state.load(Ordering::Relaxed);
        if state & (SFLGS_DEAD | SFLG_HALT) != 0 {
            return false;
        }
        let state = self.state.fetch_or(SFLG_HALT, Ordering::Release);
        halt::port_started();
        state & (SFLG_EXITING | SFLG_CLOSING) == 0
    }

    /// Port of io.c:3940 (erts_deliver_port_exit) and io.c:3653 (flush_port).
    /// The driver can terminate the port recursively during the flush callback.
    pub fn flush_port(&self) {
        // Keep process lookups invalid across the EXITING to CLOSING transition.
        let _ = self
            .state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                Some((state & !SFLG_EXITING) | SFLG_CLOSING)
            });
        if let Some(flush) = self.driver.callbacks.flush {
            crate::drv::task::call1(flush, self.data());
        }
        self.erts_port_handle_xports();
        if self.live() && self.queue_len() == 0 {
            crate::port::io::terminate_port(self);
        }
    }

    // Port of erts/emulator/beam/erl_port.h (erts_port_driver_callback_epilogue), OTP-29.1.1.
    fn driver_callback_epilogue(&self) -> i32 {
        let reds = if self.closing() && self.queue_len() == 0 {
            crate::port::io::terminate_port(self);
            CONTEXT_REDS / 50
        } else {
            0
        };
        reds + self.erts_port_handle_xports()
    }

    /// `driver_failure_atom(prt, "driver_unloaded")` under the port lock when the port is
    /// not dead and still runs a driver of `handle`.
    // Port of erts/emulator/beam/erl_bif_ddll.c:139-145 (kill_ports_driver_unloaded),
    // OTP-29.1.1.
    pub(crate) fn fail_driver_unloaded(&self, handle: io::HandlePtr) {
        let _guard = self.guard();
        if self.live() && self.driver.handle() == Some(handle) {
            self.failure(ExitReason::Atom("driver_unloaded".to_owned()), false);
        }
    }

    /// Port of io.c:6381 (driver_output2).
    fn output2(&self, header: &[u8], data: Option<&[u8]>) -> c_int {
        let state = self.state.load(Ordering::Acquire);
        if state & SFLG_CLOSING != 0 {
            // io.c:6394: a closing port delivers nothing.
            return 0;
        }
        self.add_bytes_in(header.len() + data.map_or(0, <[u8]>::len));
        if state & SFLG_DISTRIBUTION != 0 {
            // io.c:6402 (`ERTS_PORT_SFLG_DISTRIBUTION`): erts_net_message with
            // ERTS_PRTSD_DIST_ENTRY and ERTS_PRTSD_CONN_ID over the caller's buffer (`bin`
            // NULL), `hbuf` itself when there is no `buf`.
            let dep = self
                .dist_entry()
                .expect("a distribution port has ERTS_PRTSD_DIST_ENTRY");
            let buf = match data {
                Some(buf) if !buf.is_empty() => buf,
                _ => header,
            };
            crate::dist::ingest_port_data(&dep, self.dist_conn_id(), None, buf);
            return 0;
        }
        let binary = state & SFLG_BINARY_IO != 0;
        if state & SFLG_LINEBUF_IO != 0 {
            // Port of io.c:3460 (deliver_linebuf_message).
            let lines = self
                .peek_cold(|cold| {
                    cold.linebuf
                        .as_mut()
                        .map(|linebuf| linebuf.read(data.unwrap_or_default()))
                })
                .flatten()
                .unwrap_or_default();
            for (line, eol) in lines {
                crate::port::io::deliver_data(self, header, Some(&line), binary, Some(eol));
            }
        } else {
            crate::port::io::deliver_data(self, header, data, binary, None);
        }
        0
    }

    /// Port of io.c:7191 (driver_failure_term).
    fn failure(&self, reason: ExitReason, eof: bool) -> c_int {
        let state = self.state.load(Ordering::Acquire);
        if eof && state & SFLG_LINEBUF_IO != 0 {
            // Port of io.c:3478 (flush_linebuf_messages).
            let lines = self
                .peek_cold(|cold| cold.linebuf.as_mut().map(|linebuf| linebuf.flush()))
                .flatten()
                .unwrap_or_default();
            let binary = state & SFLG_BINARY_IO != 0;
            for (line, eol) in lines {
                crate::port::io::deliver_data(self, &[], Some(&line), binary, Some(eol));
            }
        }
        if state & SFLG_CLOSING != 0 {
            // Port of io.c:7206: a closing port's failure ends its limbo.
            crate::port::io::terminate_port(self);
            return 0;
        }
        if eof && state & SFLG_SOFT_EOF != 0 {
            crate::port::io::deliver_eof(self);
        } else {
            crate::port::io::exit(self, if eof { ExitReason::Normal } else { reason });
        }
        0
    }
}

/// Keep the C driver API in the final executable.
pub fn ensure_exports() {
    exports::retain_exports();
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn reports_driver_port_layout() {
        use std::mem::size_of;
        eprintln!(
            "Port={} PortMtx={} AtomicU64={} PortLocked<Option<Box<IoQueue>>>={} PortLocked<Option<Box<PortCold>>>={} \
             PortSched={} WeakPortRef={} OnceLock<Arc<dyn Any>>={}",
            size_of::<Port>(),
            size_of::<ports::raw::PortMtx>(),
            size_of::<AtomicU64>(),
            size_of::<PortLocked<Option<std::pin::Pin<Box<ErtsIOQueue>>>>>(),
            size_of::<PortLocked<Option<Box<PortCold>>>>(),
            size_of::<port_task::PortSched>(),
            size_of::<WeakPortRef>(),
            size_of::<OnceLock<Arc<dyn std::any::Any + Send + Sync>>>(),
        );
    }
}
