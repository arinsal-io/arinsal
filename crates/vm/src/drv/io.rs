//! Port of erts/emulator/beam/io.c, OTP-29.1.1.
//! The driver list, the static drivers of `erts_init_io` and the dynamic handles defined
//! in global.h.

#[allow(unsafe_code)]
mod raw;

use std::sync::atomic::{AtomicI32, AtomicIsize, Ordering};

use arinsal_term::Term;
use arinsal_thr_progress::InitOnceStatic;

use crate::ddll::DdllString;
use crate::drv::{Driver, DriverEntry, ERL_DE_LOAD_ERROR_FAILED_INIT, dl_close};
pub(crate) use raw::{DriverLinks, DriverLock, ListCell, init_driver_list_lock};
pub use raw::{
    DriverListRead, DriverListWrite, DriverPtr, HandlePtr, ProcEntryPtr, driver_list_read,
    driver_list_write,
};

/// `ERL_DE_*` (global.h).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(i32)]
pub enum Status {
    /// Loaded and available.
    Ok,
    /// Unload when the remaining references end.
    Unload,
    /// Unload after closing its ports.
    ForceUnload,
    /// Reload when the remaining references end.
    Reload,
    /// Reload after closing its ports.
    ForceReload,
    /// The driver has locked itself in memory.
    Permanent,
}

/// `ERL_DE_PROC_*` (global.h).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Awaiting {
    /// The process has loaded the driver.
    Loaded,
    /// The process observes unload and cancellation.
    AwaitUnload,
    /// The process observes only unload.
    AwaitUnloadOnly,
    /// The process observes reload.
    AwaitLoad,
}

/// `DE_ProcEntry` (global.h), allocated individually and linked head first.
pub struct ProcEntry {
    /// `proc`: the process. Valid while the entry is listed: `erts_ddll_proc_dead` removes
    /// every entry of a process before its struct is freed.
    pub(crate) proc: crate::ProcPtr,
    /// The process's use of the driver.
    pub awaiting: Awaiting,
    /// Its counted reference was released for a pending reload.
    pub dereferenced: bool,
    /// Reference stored inline in the monitor record.
    pub reference: u64,
    /// Next process entry.
    pub next: Option<ProcEntryPtr>,
}

/// Fields of `DE_Handle` protected by the driver list lock (global.h).
pub struct HandleState {
    /// `dh->handle`: the library from `erts_sys_ddll_open`.
    library: usize,
    /// Load users and monitor waiters in insertion order, newest first.
    pub procs: Option<ProcEntryPtr>,
    /// Driver load options.
    pub flags: usize,
    /// Current unload or reload state.
    pub status: Status,
    /// Path of the loaded library, excluding its extension.
    pub(crate) full_path: Option<DdllString>,
    /// Path of the library requested for reload.
    pub(crate) reload_full_path: Option<DdllString>,
    /// Driver name requested for reload.
    pub(crate) reload_driver_name: Option<DdllString>,
    /// Driver load options requested for reload.
    pub(crate) reload_flags: usize,
}

/// `DE_Handle` (global.h). It stays alive across a reload; `ddll_no_more_references`
/// frees it once `refc` drops to zero for an unload or a failed reload.
pub struct DeHandle {
    state: ListCell<HandleState>,
    /// `dh->refc`: processes, ports and jobs referencing the driver, plus one for a
    /// scheduled `ddll_no_more_references` that was overtaken by a new reference.
    refc: AtomicIsize,
    /// `dh->port_count`.
    port_count: AtomicI32,
}

impl DeHandle {
    /// Allocate the handle for a new library load.
    // Port of erl_bif_ddll.c (load_driver_entry), OTP-29.1.1.
    pub fn alloc() -> HandlePtr {
        HandlePtr::alloc(Self {
            state: ListCell::new(HandleState {
                library: 0,
                procs: None,
                flags: 0,
                status: Status::Ok,
                full_path: None,
                reload_full_path: None,
                reload_driver_name: None,
                reload_flags: 0,
            }),
            refc: AtomicIsize::new(0),
            port_count: AtomicI32::new(0),
        })
    }

    /// `erts_ddll_increment_port_count`, with the list locked.
    pub fn increment_port_count(&self) {
        self.port_count.fetch_add(1, Ordering::Relaxed);
    }

    /// `erts_ddll_decrement_port_count`, with the list locked.
    pub fn decrement_port_count(&self) {
        let old = self.port_count.fetch_sub(1, Ordering::Relaxed);
        debug_assert!(old > 0);
    }

    /// Read the number of open ports while holding the driver list lock.
    pub fn port_count(&self) -> i32 {
        self.port_count.load(Ordering::Relaxed)
    }

    /// `first_ddll_reference`, after loading the first process entry.
    pub fn first_reference(&self) {
        self.refc.store(1, Ordering::Relaxed);
    }

    /// `erts_ddll_reference_driver`, with the list locked. A transition from
    /// zero also restores the reference consumed by the queued misc operation.
    pub fn reference(&self) {
        if self.refc.fetch_add(1, Ordering::AcqRel) == 0 {
            self.refc.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// `erts_ddll_reference_referenced_driver`, with an existing reference.
    pub fn reference_referenced(&self) {
        let old = self.refc.fetch_add(1, Ordering::AcqRel);
        debug_assert!(old > 0);
    }

    /// `erts_ddll_dereference_driver`. True means the caller schedules the misc op.
    pub fn dereference(&self) -> bool {
        let old = self.refc.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(old > 0);
        old == 1
    }

    /// Release the queued operation's revival reference under the list write lock.
    /// True when no reference is left and the handle is to be unloaded.
    // Port of erl_bif_ddll.c (ddll_no_more_references), OTP-29.1.1.
    pub fn no_more_references(&self) -> bool {
        self.refc.load(Ordering::Acquire) == 0 || self.dereference()
    }

    /// Restore one process reference after reloading the same handle.
    // Port of erl_bif_ddll.c (restore_process_references), OTP-29.1.1.
    pub fn restore_reference(&self) {
        self.refc.fetch_add(1, Ordering::AcqRel);
    }
}

/// `ErtsStaticDriver` (global.h): an entry of `driver_tab`.
struct ErtsStaticDriver {
    de: DriverEntry,
    taint: bool,
}

/// `driver_tab`, as `utils/make_driver_tab` generates it for `DRV_OBJS = inet_drv
/// ram_file_drv` and no static driver libraries.
// Port of erts/emulator/utils/make_driver_tab (driver_tab.c), OTP-29.1.1.
fn driver_tab() -> [ErtsStaticDriver; 2] {
    [
        ErtsStaticDriver {
            de: &crate::inet_drv::INET_DRIVER_ENTRY,
            taint: false,
        },
        ErtsStaticDriver {
            de: &crate::drv::ram_file_drv::RAM_FILE_DRIVER_ENTRY,
            taint: false,
        },
    ]
}

/// `fd_driver` of io.c.
static FD_DRIVER: InitOnceStatic<Driver> = InitOnceStatic::new();
/// `spawn_driver` of io.c.
static SPAWN_DRIVER: InitOnceStatic<Driver> = InitOnceStatic::new();
/// `forker_driver` of io.c.
static FORKER_DRIVER: InitOnceStatic<Driver> = InitOnceStatic::new();

/// `&fd_driver`.
pub(crate) fn fd_driver() -> DriverPtr {
    DriverPtr::from_static(FD_DRIVER.get())
}

/// `&spawn_driver`.
pub(crate) fn spawn_driver() -> DriverPtr {
    DriverPtr::from_static(SPAWN_DRIVER.get())
}

/// `&forker_driver`.
pub(crate) fn forker_driver() -> DriverPtr {
    DriverPtr::from_static(FORKER_DRIVER.get())
}

/// Set up `fd_driver`, `spawn_driver` and `forker_driver`, then add the drivers of
/// `driver_tab` in order, with the list write-locked and the recursion flag set.
// Port of erts/emulator/beam/io.c (erts_init_io), OTP-29.1.1.
pub(crate) fn init_static_drivers() {
    raw::set_driver_list_lock_status(true);
    let mut list = driver_list_write();
    for (slot, de) in [
        (&FD_DRIVER, &crate::spawn_drv::FD_DRIVER_ENTRY),
        (&SPAWN_DRIVER, &crate::spawn_drv::SPAWN_DRIVER_ENTRY),
        (
            &FORKER_DRIVER,
            &crate::spawn_drv::forker::FORKER_DRIVER_ENTRY,
        ),
    ] {
        let (driver, init) = Driver::init_driver(de, None).expect("static driver entry");
        slot.init(driver);
        if let Some(init) = init {
            call_c_init(init);
        }
    }
    for dp in driver_tab() {
        erts_add_driver_entry(Some(&mut list), dp.de, None, dp.taint);
    }
    raw::set_driver_list_lock_status(false);
}

/// Allocate a driver for `de`, add it to the head of the list and run the entry's
/// `init`; a failing `init` takes the head off again. If taking the write lock here,
/// publish the recursion marker before invoking the driver.
// Port of erts/emulator/beam/io.c (erts_add_driver_entry, init_driver), OTP-29.1.1.
fn erts_add_driver_entry(
    list: Option<&mut DriverListWrite>,
    de: DriverEntry,
    handle: Option<HandlePtr>,
    taint: bool,
) -> i32 {
    let Some((driver, init)) = Driver::init_driver(de, handle) else {
        return ERL_DE_LOAD_ERROR_FAILED_INIT;
    };
    let name_atom = driver.name_atom();
    let dp = DriverPtr::alloc(driver);
    let locked_here = list.is_none();
    let mut acquired;
    let list = match list {
        Some(list) => list,
        None => {
            acquired = driver_list_write();
            &mut acquired
        }
    };
    list.insert(dp);
    if locked_here {
        raw::set_driver_list_lock_status(true);
    }
    // `init` may remove this entry (inet_init removes the dummy inet driver), so `dp` is
    // read again only when `init` failed.
    let err = init.map_or(0, call_c_init);
    if taint {
        crate::natives::erl_nif::erts_add_taint(Term::atom(name_atom));
    }
    if err != 0 {
        list.restore_head_after_failed_init(dp);
        raw::erts_destroy_driver(dp);
    }
    if locked_here {
        raw::set_driver_list_lock_status(false);
    }
    err
}

/// Add a linked-in entry and ignore its initialization result.
// Port of erts/emulator/beam/io.c (add_driver_entry), OTP-29.1.1.
pub(crate) fn add_driver_entry(de: DriverEntry) {
    let mut existing = raw::locked_driver_list();
    erts_add_driver_entry(existing.as_mut(), de, None, false);
}

/// `remove_driver_entry`: `1` when removed, `0` when not listed, `-1` for a
/// dynamically loaded driver.
// Port of erts/emulator/beam/io.c (remove_driver_entry), OTP-29.1.1.
pub(crate) fn remove_driver_entry(de: DriverEntry) -> i32 {
    let mut list = raw::maybe_lock_driver_list();
    let Some(dp) = list.find(|driver| driver.entry() == de) else {
        return 0;
    };
    if dp.handle().is_some() {
        return -1;
    }
    list.unlink(dp);
    raw::erts_destroy_driver(dp);
    1
}

/// Intern the driver entry's C name using `init_driver`'s Latin-1 encoding.
// Port of io.c (init_driver) and erl_bif_ddll.c (mkatom), OTP-29.1.1.
pub fn driver_name_atom(name: &[u8]) -> arinsal_term::Atom {
    arinsal_term::global_atoms()
        .put(name, arinsal_term::AtomEncoding::Latin1, true)
        .expect("driver name atom")
}

/// Run a C entry's `init`.
pub(crate) fn call_c_init(init: crate::drv::InitFn) -> i32 {
    raw::call_init(init)
}

impl DriverListWrite {
    /// Open the library, then add its driver to the head of the list before running the
    /// entry's `init`. `Ok` or the load error code.
    // Port of erts/emulator/beam/erl_bif_ddll.c (do_load_driver_entry), OTP-29.1.1.
    pub fn do_load_driver_entry(
        &mut self,
        handle: HandlePtr,
        path: &[u8],
        name: &[u8],
    ) -> Result<(), i32> {
        let (library, entry) = crate::drv::sys_ddll_load(self, path, name)?;
        handle.refc.store(0, Ordering::Relaxed);
        handle.port_count.store(0, Ordering::Relaxed);
        let state = self.state_mut(handle);
        state.library = library;
        state.full_path = Some(DdllString::alloc(path));
        state.flags = 0;
        state.status = Status::Ok;

        if erts_add_driver_entry(Some(self), entry, Some(handle), true) != 0 {
            let state = self.state_mut(handle);
            state.full_path = None;
            state.library = 0;
            dl_close(self, library);
            return Err(ERL_DE_LOAD_ERROR_FAILED_INIT);
        }
        Ok(())
    }

    /// Unlink the driver of this handle, invoke its `finish`, close its library and free
    /// the driver. The driver's name.
    // Port of erts/emulator/beam/erl_bif_ddll.c (do_unload_driver_entry), OTP-29.1.1.
    pub fn do_unload_driver_entry(&mut self, handle: HandlePtr) -> arinsal_term::Atom {
        let driver = self
            .find(|driver| driver.handle() == Some(handle))
            .expect("deferred unload owns a linked driver handle");
        self.unlink(driver);
        let name = driver.name_atom();
        driver.finish();
        let library = std::mem::take(&mut self.state_mut(handle).library);
        dl_close(self, library);
        raw::erts_destroy_driver(driver);
        name
    }
}

/// `async_ready` on the locked port `p`: run the driver's `ready_async` with the job data;
/// `true` when the driver has none and the data still needs `async_free`.
// Port of erts/emulator/beam/io.c:5368 (async_ready), OTP-29.1.1.
pub(crate) fn async_ready(p: &crate::drv::Port, data: *mut std::ffi::c_void) -> bool {
    use arinsal_erts_process::MsaccState;
    use arinsal_erts_process::msacc::erts_msacc_push_and_set_state;
    let mut need_free = true;
    if let Some(ready_async) = p.f_driver().ready_async {
        let _msacc = erts_msacc_push_and_set_state(MsaccState::Port);
        crate::drv::task::call2(ready_async, p.data(), data);
        need_free = false;
    }
    p.driver_callback_epilogue();
    need_free
}

/// `erts_get_heart_port()`: the id of the live port registered as `heart_port`, found by an
/// immediate atom compare over the port table, so a crash dump never takes the atom or the
/// register lock a crashing thread may hold.
// Port of erts/emulator/beam/io.c:7762 (erts_get_heart_port), OTP-29.1.1.
pub(crate) fn erts_get_heart_port() -> Option<Term> {
    let mut heart_port = None;
    crate::port::port_tab_for_each(|port| {
        // "only examine undead or alive ports"; "immediate atom compare".
        if heart_port.is_none()
            && port.is_valid()
            && port.registered_atom() == Some(arinsal_term::atoms::HEART_PORT)
        {
            heart_port = Some(port.id());
        }
    });
    heart_port
}

/// Close every viable socket through its driver's `emergency_close` before a crash dump is
/// written (the epmd sockets above all).
// Port of erts/emulator/beam/io.c:7785 (erts_emergency_close_ports), OTP-29.1.1.
pub(crate) fn erts_emergency_close_ports() {
    crate::port::port_tab_for_each(|port| port.emergency_close());
}
