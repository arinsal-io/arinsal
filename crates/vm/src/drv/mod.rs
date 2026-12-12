//! Linked-in driver host: loads OTP 29 `erl_driver.h` drivers and runs their callbacks.
//!
//! [`Driver::load`] is `do_load_driver_entry` (erl_bif_ddll.c) plus `init_driver`
//! (io.c). A [`Port`] is the driver side of one port: `start`, `output`/`outputv`,
//! `control`, `call` and `stop`. Message delivery, exits and scheduling call
//! `crate::port::io` directly, as io.c does. [`io`] owns the driver list.
//!
//! The emulator exports the `erl_driver.h` symbols to the Unix dynamic loader.
// Port of erts/emulator/beam/io.c, OTP-29.1.1.
#![allow(clippy::not_unsafe_ptr_arg_deref)]
#![deny(unsafe_code)]

pub(crate) mod binary;
pub mod check_io;
mod erl_async;
pub mod halt;
pub mod io;
pub(crate) mod linebuf;
mod native;
pub(crate) use mem::{drv_data_alloc, drv_data_free, drv_data_mut};
pub(crate) use native::{control_bytes, ctl_reply, drvport2port, output_bytes, outputv_ev};
pub(crate) use task::fd_of as event_fd;
pub mod port_task;
pub mod ports;
mod ram_file_drv;
#[allow(unsafe_code)]
pub(crate) mod raw;
use raw::{CallFn, VoidFn};
pub(crate) use raw::{ControlFn, DrvFn1, DrvFn2, InitFn, OutputFn, OutputvFn, StartFn};
pub(crate) use raw::{dl_close, dl_open, dl_sym, sys_ddll_load};
use raw::{exports, exports_lib};
pub mod sched_stat;
mod select;
pub(crate) mod task;

pub use erl_async::{
    AsyncReadyClean, ERTS_DEFAULT_NO_ASYNC_THREADS, ERTS_MAX_NO_OF_ASYNC_THREADS,
    erts_async_ready_clean, erts_check_async_ready, erts_exit_flush_async,
    erts_get_async_ready_queue, erts_init_async, set_async_thread_stack_size, set_async_threads,
};
pub(crate) use erl_async::{driver_async, driver_async_port_key, erts_async_max_threads};
pub(crate) mod mem;
pub mod termspec;
pub(crate) mod threads;

use arinsal_drv::erl_io_queue::ErtsIOQueue;
use arinsal_drv::{errno_id, thr_queue};
pub use msacc::raw::erts_msacc_init_thread;
mod msacc {
    #[allow(unsafe_code)]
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

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::mem::offset_of;
use std::sync::atomic::{
    AtomicI32, AtomicI64, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};

pub use crate::port::io::driver_api::{BUSY_MSGQ_DISABLED, ErlDrvMonitor};
pub(crate) use crate::port::io::driver_api::{BUSY_MSGQ_LIM_MAX, BUSY_MSGQ_LIM_MIN};
pub use binary::ErlDrvBinary;
use linebuf::LineBufPtr;
pub(crate) use select::{ErtsResource, driver_select, nif_select};
pub use select::{
    READ as SELECT_READ, USE as SELECT_USE, USE_NO_CALLBACK as SELECT_USE_NO_CALLBACK,
    WRITE as SELECT_WRITE,
};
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
/// `ERL_DRV_FLAG_USE_PORT_LOCKING` (erl_driver.h).
pub(crate) const ERL_DRV_FLAG_USE_PORT_LOCKING: i32 = layout::ERL_DRV_FLAG_USE_PORT_LOCKING as i32;
/// `ERL_DRV_FLAG_NO_BUSY_MSGQ` (erl_driver.h).
pub(crate) const ERL_DRV_FLAG_NO_BUSY_MSGQ: i32 = 1 << 2;
pub(crate) const DRIVER_CALL_KEEP_BUFFER: c_uint = layout::DRIVER_CALL_KEEP_BUFFER as c_uint;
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
/// `ERL_DRV_ERROR_BADARG`: `start` failed with `badarg`.
pub(crate) const ERL_DRV_ERROR_BADARG: DrvData = std::ptr::without_provenance_mut(usize::MAX - 2);
pub(crate) type DrvPortPtr = *mut c_void;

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

/// `erts_driver_t` (global.h): a linked-in or dynamically loaded driver on `driver_list`,
/// or one of the static drivers of `erts_init_io`. Drivers are allocated by
/// `erts_add_driver_entry` and freed by `remove_driver_entry` or, for a dynamically loaded
/// driver, by `ddll_no_more_references`; ports refer to them through [`io::DriverPtr`].
// Port of erts/emulator/beam/global.h (struct erts_driver_t_), OTP-29.1.1.
#[repr(C)]
pub struct Driver {
    /// `next` and `prev`, protected by `erts_driver_list_lock`.
    links: io::ListCell<io::DriverLinks>,
    name_atom: arinsal_term::Term,
    /// `drv->name` points into the live driver's entry.
    name: *const c_char,
    version: [i32; 2],
    flags: i32,
    handle: Option<io::HandlePtr>,
    /// `drv->lock`: the driver lock of drivers without `ERL_DRV_FLAG_USE_PORT_LOCKING`
    /// (io.c:7567), allocated apart from the driver as `ERTS_ALC_T_DRIVER_LOCK`.
    pub(crate) lock: Option<io::DriverLock>,
    /// `drv->entry`, matched by `remove_driver_entry`.
    entry: DriverEntry,
    pub(crate) start: Option<StartFn>,
    pub(crate) stop: Option<DrvFn1>,
    finish: Option<VoidFn>,
    pub(crate) flush: Option<DrvFn1>,
    pub(crate) output: OutputFn,
    pub(crate) outputv: Option<OutputvFn>,
    pub(crate) control: Option<ControlFn>,
    pub(crate) call: Option<CallFn>,
    pub(crate) ready_input: DrvFn2,
    pub(crate) ready_output: DrvFn2,
    pub(crate) timeout: DrvFn1,
    pub(crate) ready_async: Option<DrvFn2>,
    pub(crate) process_exit: Option<extern "C" fn(DrvData, *mut ErlDrvMonitor)>,
    pub(crate) stop_select: DrvFn2,
    pub(crate) emergency_close: Option<DrvFn1>,
}

/// `ErlDrvEntry *de` as `init_driver` and `remove_driver_entry` take it.
pub(crate) type DriverEntry = *const ErlDrvEntry;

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

impl Driver {
    /// Whether this driver supplies the optional `erts_driver_t.outputv` callback.
    pub fn has_outputv(&self) -> bool {
        self.outputv.is_some()
    }

    /// The fields `init_driver` sets from the entry, and the entry's `init` for the
    /// caller to run once the driver is listed. `None` for a C entry that cannot be read.
    // Port of erts/emulator/beam/io.c:7554 (init_driver), OTP-29.1.1.
    pub(crate) fn init_driver(
        de: DriverEntry,
        handle: Option<io::HandlePtr>,
    ) -> Option<(Self, Option<InitFn>)> {
        let entry = mem::deref(de).copied()?;
        let name = mem::cstr(entry.driver_name)?.to_bytes();
        let version = [entry.major_version, entry.minor_version];
        let flags = entry.driver_flags;
        let name_atom = io::driver_name_atom(name);
        let driver = Self {
            links: io::ListCell::new(io::DriverLinks::default()),
            name_atom: arinsal_term::Term::atom(name_atom),
            name: entry.driver_name,
            version,
            flags,
            handle,
            lock: (flags & ERL_DRV_FLAG_USE_PORT_LOCKING == 0)
                .then(|| io::DriverLock::alloc(name_atom)),
            entry: de,
            start: entry.start,
            stop: entry.stop,
            finish: entry.finish,
            flush: entry.flush,
            output: entry.output.unwrap_or(raw::no_output_callback),
            outputv: entry.outputv,
            control: entry.control,
            call: entry.call,
            ready_input: entry.ready_input.unwrap_or(raw::no_ready_input_callback),
            ready_output: entry.ready_output.unwrap_or(raw::no_ready_output_callback),
            timeout: entry.timeout.unwrap_or(raw::no_timeout_callback),
            ready_async: entry.ready_async,
            process_exit: entry.process_exit,
            stop_select: entry.stop_select.unwrap_or(raw::no_stop_select_callback),
            emergency_close: if version >= [3, 2] {
                entry.emergency_close
            } else {
                None
            },
        };
        Some((driver, entry.init))
    }

    /// The entry's dynamic handle. Linked-in entries have no handle.
    pub fn handle(&self) -> Option<io::HandlePtr> {
        self.handle
    }

    /// The entry compared by `remove_driver_entry`.
    pub(crate) fn entry(&self) -> DriverEntry {
        self.entry
    }

    /// `drv->name_atom`.
    pub fn name_atom(&self) -> arinsal_term::Atom {
        arinsal_term::Atom(self.name_atom.atom_val() as u32)
    }

    /// Driver name for diagnostics.
    pub fn name(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(self.name_bytes())
    }

    /// The entry's C name for bytewise lookup.
    pub fn name_bytes(&self) -> &[u8] {
        mem::cstr(self.name)
            .expect("live driver entry name")
            .to_bytes()
    }

    /// `driver_flags` of the entry.
    pub fn flags(&self) -> i32 {
        self.flags
    }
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
/// `ERTS_PORT_SFLG_PORT_DEBUG` (DEBUG builds only): set by `create_port` and asserted by
/// `erts_port_free`, so no state update clears the flags unintentionally.
#[cfg(debug_assertions)]
pub const SFLG_PORT_DEBUG: u32 = 1 << 31;

/// `ERTS_PORT_SFLGS_DEAD`.
pub const SFLGS_DEAD: u32 = SFLG_FREE | SFLG_INITIALIZING;
/// `ERTS_PORT_SFLGS_INVALID_DRIVER_LOOKUP`.
pub const SFLGS_INVALID_DRIVER_LOOKUP: u32 = SFLGS_DEAD | SFLG_INVALID;
/// `ERTS_PORT_SFLGS_INVALID_LOOKUP` for operations that require an open port.
pub const SFLGS_INVALID_LOOKUP: u32 = SFLGS_INVALID_DRIVER_LOOKUP | SFLG_EXITING | SFLG_CLOSING;
/// `ERTS_PORT_SFLGS_INVALID_TRACER_LOOKUP`: a distribution port is never a tracer or profiler.
pub const SFLGS_INVALID_TRACER_LOOKUP: u32 = SFLGS_INVALID_LOOKUP | SFLG_DISTRIBUTION;

/// `Port` (`struct _erl_drv_port`): the one port record, with `ErtsPTabElementCommon` first
/// and the driver fields after it. The count of its [`PortRef`]s is `common.refc`.
// Port of erts/emulator/beam/erl_port.h:146 (struct _erl_drv_port) and erl_ptab.h:79
// (ErtsPTabElementCommon), OTP-29.1.1.
#[repr(C)]
pub struct PortStruct {
    // --- common (ErtsPTabElementCommon) ---
    /// `prt->common`: the same `ErtsPTabElementCommon` as the process prefix. `refc` counts the
    /// [`PortRef`]s; `u.alive` holds `reg`, `ERTS_P_LINKS`, `ERTS_P_LT_MONITORS` and
    /// `ERTS_P_MONITORS` ([`Port::links`] and friends), `u.release` the later op that frees
    /// the port, and `tracee` the tracer references.
    pub(crate) common: arinsal_term::ptab::ErtsPTabElementCommon,
    /// `prt->drv_ptr`, kept alive by the port's DDLL reference until `erts_port_free`.
    pub(crate) driver: io::DriverPtr,
    // --- Port ---
    /// `prt->sched`: the port's task queues and scheduling flags.
    sched: port_task::PortSched,
    /// `prt->timeout_task`.
    pub(crate) timeout_task: port_task::ErtsPortTaskHandle,
    /// `prt->lock`: `drv->lock`, or the port's own `erts_mtx_t` placed after the struct in
    /// the same `ERTS_ALC_T_PORT` block ([`ports::raw::NewPort::init`]).
    lock: std::ptr::NonNull<ports::raw::PortMtx>,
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
    queue: std::mem::MaybeUninit<ErtsIOQueue>,
    /// `prt->name`: the `open_port` name, NUL terminated at the end of the port's block.
    name: std::ptr::NonNull<u8>,
    /// `sys_strlen(prt->name)`.
    name_len: usize,
    drv_data: AtomicUsize,
    os_pid: AtomicI64,
    /// `prt->suspended`: processes suspended on the busy port; under `sched.mtx`
    /// ([`Port::locked_suspended`]).
    suspended: port_task::SuspendedProcs,
    /// `prt->linebuf`: the `{line, N}` buffer, NULL until `open_port` allocates it; under
    /// `prt->lock`.
    linebuf: Option<LineBufPtr>,
    state: AtomicU32,
    control_flags: AtomicI32,
    /// `prt->port_data_lock` (a `threads::PortDataLock`), zero when none.
    pdl: AtomicUsize,
    /// `prt->psd`: the `ErtsPrtSD *` allocated by the first non-NULL `erts_prtsd_set`.
    // Port of erts/emulator/beam/erl_port.h (struct _erl_drv_port: psd), OTP-29.1.1.
    psd: AtomicPtr<ErtsPrtSD>,
    /// `prt->reds`: reductions used by the running task (`erl_drv_consume_timeslice`).
    reds: AtomicI32,
    /// `prt->async_open_port`: the `ERTS_ALC_T_PRTSD` block of an `open_port` waiting for
    /// `erl_drv_init_ack`, NULL otherwise; under `prt->lock`.
    async_open_port: *mut AsyncOpenPort,
}

/// The block behind `prt->async_open_port`: the opener and the reference of its
/// `{Ref, Result}` reply.
// Port of erts/emulator/beam/erl_port.h (struct _erl_drv_port: async_open_port), OTP-29.1.1.
#[repr(C)]
pub(crate) struct AsyncOpenPort {
    pub(crate) to: crate::Pid,
    pub(crate) r#ref: [u32; 3],
}

const _: () = {
    assert!(offset_of!(Driver, name_atom) == 2 * size_of::<*const Driver>());
    assert!(offset_of!(Driver, start) == 9 * size_of::<usize>());
    assert!(size_of::<Driver>() == 24 * size_of::<usize>());
    assert!(std::mem::size_of::<io::DriverPtr>() == std::mem::size_of::<*const ()>());
    assert!(std::mem::size_of::<crate::trace::TracerRefs>() == std::mem::size_of::<*mut ()>());
};

/// `ErtsPrtSD`: port-specific data for very rarely used values, one `ERTS_ALC_T_PRTSD`
/// block. Slots are written under `prt->lock` and read without it.
// Port of erts/emulator/beam/erl_port.h:116-124 (ErtsPrtSD), OTP-29.1.1.
#[repr(C)]
pub(crate) struct ErtsPrtSD {
    data: [AtomicPtr<std::ffi::c_void>; ERTS_PRTSD_SIZE],
}

/// `ERTS_PRTSD_SCHED_ID`.
pub(crate) const ERTS_PRTSD_SCHED_ID: usize = 0;
/// `ERTS_PRTSD_DIST_ENTRY`.
pub(crate) const ERTS_PRTSD_DIST_ENTRY: usize = 1;
/// `ERTS_PRTSD_CONN_ID`.
pub(crate) const ERTS_PRTSD_CONN_ID: usize = 2;
/// `ERTS_PRTSD_SIZE`.
const ERTS_PRTSD_SIZE: usize = 3;

pub use ports::raw::{Port, PortRef};

impl Port {
    /// The busy message queue limits (`prt->bpq` limits): the defaults until set.
    pub(crate) fn msgq_limits(&self) -> crate::port::io::driver_api::MsgqLimits {
        match self.bpq() {
            Some(bpq) => crate::port::io::driver_api::MsgqLimits {
                low: bpq.low.load(Ordering::Acquire),
                high: bpq.high.load(Ordering::Acquire),
                enabled: true,
            },
            None => crate::port::io::driver_api::MsgqLimits {
                enabled: false,
                ..crate::port::io::driver_api::MSGQ_LIMITS_DEFAULT
            },
        }
    }
}

/// Set in `Port::caller` while a callback has a caller (pid data 0 is a valid pid).
const CALLER_SET: u64 = 1 << 63;

/// The port of a driver-side handle, `None` (`ERTS_INVALID_ERL_DRV_PORT`) once a driver
/// callback terminated it. The calling driver holds the port lock or its PDL, so the port
/// stays allocated without a reference.
// Port of erts/emulator/beam/erl_port.h (erts_drvport2port, erts_drvport2port_state),
// OTP-29.1.1.
pub(crate) fn erts_drvport2port(drvport: DrvPortPtr) -> Option<Port> {
    let prt = Port::from_drv_port(drvport)?;
    prt.is_valid().then_some(prt)
}

impl PortStruct {
    /// The fields of a port of `driver`, connected to `owner`, whose `lock` and `name` the
    /// creator placed in the port's block; [`Port::start`] runs the driver.
    // Port of erts/emulator/beam/io.c:352 (create_port, the field init), OTP-29.1.1.
    pub(crate) fn new(
        driver: io::DriverPtr,
        lock: std::ptr::NonNull<ports::raw::PortMtx>,
        bpq: *mut port_task::ErtsPortTaskBusyPortQ,
        name: (std::ptr::NonNull<u8>, usize),
        owner: crate::Pid,
    ) -> Self {
        PortStruct {
            common: {
                let common = arinsal_term::ptab::ErtsPTabElementCommon::new();
                common.id.store(
                    arinsal_term::Term::NON_VALUE.tagged_word(),
                    Ordering::Relaxed,
                );
                common
                    .timer
                    .store(crate::erl_process::PTMR_NONE, Ordering::Relaxed);
                common
            },
            // erl_port_task.h (erts_port_task_pre_init_sched): `taskq.bpq` is the busy port
            // queue `create_port` placed in the block, or NULL.
            sched: port_task::PortSched {
                bpq: std::sync::atomic::AtomicPtr::new(bpq),
                ..Default::default()
            },
            timeout_task: port_task::ErtsPortTaskHandle::new(),
            lock,
            xports: ports::raw::XPorts::default(),
            run_queue: ports::PortRunQueue::default(),
            connected: AtomicU64::new(owner.data()),
            caller: AtomicU64::new(0),
            data: crate::port::PortDataCell::new(crate::port::PORT_DATA_UNDEFINED),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            queue: std::mem::MaybeUninit::uninit(),
            name: name.0,
            name_len: name.1,
            driver,
            drv_data: AtomicUsize::new(0),
            os_pid: AtomicI64::new(-1),
            // io.c (create_port): `prt->suspended = NULL`.
            suspended: port_task::SuspendedProcs::default(),
            linebuf: None,
            state: AtomicU32::new(0),
            control_flags: AtomicI32::new(0),
            pdl: AtomicUsize::new(0),
            psd: AtomicPtr::new(std::ptr::null_mut()),
            reds: AtomicI32::new(0),
            async_open_port: std::ptr::null_mut(),
        }
    }
}

impl Port {
    /// Port of erl_port.h (ERTS_PORT_GET_CONNECTED), OTP-29.1.1.
    pub fn connected(&self) -> u64 {
        self.f_connected().load(Ordering::Relaxed)
    }

    /// Port of erl_port.h (ERTS_PORT_SET_CONNECTED), OTP-29.1.1.
    pub fn set_connected(&self, connected: u64) {
        self.f_connected().store(connected, Ordering::Release);
    }

    /// `prt->common.id`.
    pub fn id(&self) -> arinsal_term::Term {
        ports::raw::port_id(*self)
    }

    /// Set `prt->common.id` and INITIALIZING before publication in `erts_port`.
    // Port of erts/emulator/beam/io.c (insert_port_struct), OTP-29.1.1.
    pub(crate) fn init_id(&self, id: arinsal_term::Term) {
        self.f_common()
            .id
            .store(id.tagged_word(), Ordering::Relaxed);
        self.f_state().store(SFLG_INITIALIZING, Ordering::Release);
    }

    /// `prt->bytes_in` as read by `port_info` under the port lock.
    pub fn bytes_in(&self) -> u64 {
        self.f_bytes_in().load(Ordering::Relaxed)
    }

    /// `prt->bytes_out` as read by `port_info` under the port lock.
    pub fn bytes_out(&self) -> u64 {
        self.f_bytes_out().load(Ordering::Relaxed)
    }

    /// `erts_atomic32_read_bor_nob(&prt->state, ERTS_PORT_SFLG_CHECK_FD_CLEANUP)`
    /// (erl_check_io.c:1173).
    pub(crate) fn set_check_fd_cleanup(&self) {
        self.f_state()
            .fetch_or(SFLG_CHECK_FD_CLEANUP, Ordering::Relaxed);
    }

    /// Check and clear `ERTS_PORT_SFLG_CHECK_FD_CLEANUP` (erl_port_task.c:595-598).
    pub(crate) fn check_fd_cleanup_flag(&self) -> bool {
        self.f_state().load(Ordering::Relaxed) & SFLG_CHECK_FD_CLEANUP != 0
    }

    pub(crate) fn clear_check_fd_cleanup(&self) {
        self.f_state()
            .fetch_and(!SFLG_CHECK_FD_CLEANUP, Ordering::Relaxed);
    }

    /// `internal_port_number(prt->common.id)`, as `#Port<0.N>` prints it.
    // Port of erts/emulator/beam/erl_node_container_utils.h:205 (internal_port_number),
    // OTP-29.1.1.
    pub fn number(&self) -> u64 {
        crate::port::internal_port_data(self.id())
    }

    /// The port's driver.
    pub fn driver(&self) -> &Driver {
        self.f_driver()
    }

    /// `prt->drv_ptr`.
    pub fn drv_ptr(&self) -> io::DriverPtr {
        *self.f_driver()
    }

    /// Caller during a callback as pid data, zero otherwise (`prt->caller`).
    pub fn caller(&self) -> u64 {
        self.caller_data().unwrap_or(0)
    }

    /// Pid data of the caller during a callback.
    pub(crate) fn caller_data(&self) -> Option<u64> {
        let caller = self.f_caller().load(Ordering::Acquire);
        (caller & CALLER_SET != 0).then_some(caller & !CALLER_SET)
    }

    /// `prt->caller = pid`.
    pub(crate) fn set_caller(&self, caller: u64) {
        self.f_caller()
            .store(caller | CALLER_SET, Ordering::Release);
    }

    /// `prt->caller = NIL`.
    pub(crate) fn clear_caller(&self) {
        self.f_caller().store(0, Ordering::Release);
    }

    /// Whether the port is closing (`ERTS_PORT_SFLG_CLOSING`).
    pub(crate) fn closing(&self) -> bool {
        self.f_state().load(Ordering::Acquire) & SFLG_CLOSING != 0
    }

    /// `prt->control_flags`.
    pub fn control_flags(&self) -> i32 {
        self.f_control_flags().load(Ordering::Acquire)
    }

    /// Port of erl_port.h (ERTS_Port2ErlDrvPort), OTP-29.1.1.
    pub(crate) fn handle(&self) -> DrvPortPtr {
        self.as_ptr().cast()
    }

    /// Not yet terminated (`!ERTS_PORT_SFLGS_INVALID_DRIVER_LOOKUP`).
    pub(crate) fn is_valid(&self) -> bool {
        self.f_state().load(Ordering::Acquire) & SFLGS_INVALID_DRIVER_LOOKUP == 0
    }

    pub(crate) fn data(&self) -> DrvData {
        self.f_drv_data().load(Ordering::Acquire) as DrvData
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

    /// Port of erl_port_task.c:1282 (erl_drv_consume_timeslice): `true` when the task
    /// has used up its slice.
    pub(crate) fn consume_timeslice(&self, percent: c_int) -> bool {
        let percent = percent.clamp(1, 100);
        let used = percent * ((CONTEXT_REDS + 99) / 100);
        let total = self.f_reds().fetch_add(used, Ordering::AcqRel) + used;
        if total < CONTEXT_REDS {
            return false;
        }
        self.f_reds().store(CONTEXT_REDS, Ordering::Release);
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
        self.f_state().load(Ordering::Acquire)
    }

    /// `erts_atomic32_read_bor_mb(&prt->state, flags)`: the state before.
    pub(crate) fn port_state_read_bor_mb(&self, flags: u32) -> u32 {
        self.f_state().fetch_or(flags, Ordering::SeqCst)
    }

    /// `erts_atomic32_set_relb(&prt->state, state)`: `create_port` takes the port out of
    /// `ERTS_PORT_SFLG_INITIALIZING` once it is in the table, still locked by its creator.
    // Port of erts/emulator/beam/io.c:452 (create_port), OTP-29.1.1.
    pub(crate) fn state_set_relb(&self, state: u32) {
        self.f_state().store(state, Ordering::Release);
    }

    /// `erts_atomic32_read_bor_nob(&prt->state, ERTS_PORT_SFLG_DISTRIBUTION)` (setnode_3), or
    /// `read_band` with its complement (setnode_3 failure, erts_deliver_port_exit).
    // Port of erts/emulator/beam/dist.c:5297, :5316 and io.c:3918, OTP-29.1.1.
    pub(crate) fn set_distribution(&self, on: bool) {
        if on {
            self.f_state()
                .fetch_or(SFLG_DISTRIBUTION, Ordering::Relaxed);
        } else {
            self.f_state()
                .fetch_and(!SFLG_DISTRIBUTION, Ordering::Release);
        }
    }

    /// `erts_link_tree_insert(&ERTS_P_LINKS(port), port_lnk)`: the port's half of its opener's
    /// link, under the port lock the opener holds.
    // Port of erts/emulator/beam/erl_bif_port.c:100 (erts_internal_open_port_2), OTP-29.1.1.
    pub(crate) fn add_owner_link(&self, owner: crate::Pid) {
        self.links().with(*self, |links| {
            links.insert(crate::proc_create::port_peer_link(owner))
        });
    }

    /// `prt->linebuf = allocate_linebuf(size)` when the port has none; whether it was allocated.
    // Port of erts/emulator/beam/erl_bif_port.c:1136 (open_port), OTP-29.1.1.
    pub(crate) fn allocate_linebuf(&self, size: usize) -> bool {
        self.locked_linebuf(self.lock().is_locked(), |linebuf| {
            let absent = linebuf.is_none();
            if absent {
                *linebuf = Some(LineBufPtr::allocate_linebuf(size));
            }
            absent
        })
    }

    /// `erts_atomic32_read_bor_relb(&prt->state, flags)`.
    pub(crate) fn port_state_read_bor_relb(&self, flags: u32) -> u32 {
        self.f_state().fetch_or(flags, Ordering::Release)
    }

    /// `sizeof(LineBuf) + prt->linebuf->ovsiz` when `{line, N}` is active, else 0.
    // Port of erts/emulator/beam/erl_bif_info.c:3840-3841 (erts_bld_port_info), OTP-29.1.1.
    pub(crate) fn linebuf_memory(&self) -> u64 {
        self.locked_linebuf(self.lock().is_locked(), |linebuf| {
            linebuf.as_ref().map_or(0, LineBufPtr::memory_bytes)
        })
    }

    /// Whether this port has been counted by `handle_reap_ports`.
    pub fn is_halting(&self) -> bool {
        self.f_state().load(Ordering::Relaxed) & SFLG_HALT != 0
    }

    /// Check whether `handle_reap_ports` needs to lock this port.
    // Port of erts/emulator/beam/erl_process.c:2537 (handle_reap_ports, the port loop body),
    // OTP-29.1.1.
    pub fn can_reap(&self) -> bool {
        self.f_state().load(Ordering::Acquire) & (SFLGS_DEAD | SFLG_HALT) == 0
    }

    /// Under the port lock, recheck the state, set `ERTS_PORT_SFLG_HALT` and count the port.
    /// Returns whether to deliver `killed` while still holding the lock.
    // Port of erts/emulator/beam/erl_process.c:2563-2576 (handle_reap_ports), OTP-29.1.1.
    pub fn set_halt(&self) -> bool {
        let state = self.f_state().load(Ordering::Relaxed);
        if state & (SFLGS_DEAD | SFLG_HALT) != 0 {
            return false;
        }
        let state = self.f_state().fetch_or(SFLG_HALT, Ordering::Release);
        halt::port_started();
        state & (SFLG_EXITING | SFLG_CLOSING) == 0
    }

    // Port of erts/emulator/beam/erl_port.h (erts_port_driver_callback_epilogue), OTP-29.1.1.
    fn driver_callback_epilogue(&self) -> i32 {
        let reds = if self.closing() && self.queue_len() == 0 {
            crate::port::io::erts_terminate_port(self);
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
        if self.live() && self.f_driver().handle() == Some(handle) {
            self.driver_failure_atom(b"driver_unloaded");
        }
    }
}
