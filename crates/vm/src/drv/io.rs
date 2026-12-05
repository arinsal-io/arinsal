//! Port of erts/emulator/beam/io.c, OTP-29.1.1.
//! The driver list and the dynamic handles defined in global.h.

mod raw;

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicIsize, Ordering};

use arinsal_term::Term;

use crate::drv::{Driver, ERL_DE_LOAD_ERROR_FAILED_INIT, ErlDrvEntry, dl_close};
pub(crate) use raw::{DriverLinks, ListCell, init_driver_list_lock};
pub use raw::{DriverListRead, DriverListWrite, driver_list_read, driver_list_write};

/// `ERL_DE_*` (global.h).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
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
    /// Internal pid identifying the process.
    pub pid: Term,
    /// The process's use of the driver.
    pub awaiting: Awaiting,
    /// Its counted reference was released for a pending reload.
    pub dereferenced: bool,
    /// Reference stored inline in the monitor record.
    pub reference: u64,
    /// Next process entry.
    pub next: Option<Box<Self>>,
}

/// Fields of `DE_Handle` protected by the driver list lock (global.h).
pub struct HandleState {
    library: usize,
    /// Load users and monitor waiters in insertion order, newest first.
    pub procs: Option<Box<ProcEntry>>,
    /// Driver load options.
    pub flags: u32,
    /// Current unload or reload state.
    pub status: Status,
    /// Path of the loaded library, excluding its extension.
    pub full_path: Option<Vec<u8>>,
    /// Path, name and flags for a pending reload.
    pub reload: Option<(Vec<u8>, Vec<u8>, u32)>,
}

/// `DE_Handle` (global.h). It stays alive across a reload and is shared by the
/// driver entry and any scheduled `ddll_no_more_references` operation.
pub struct DeHandle {
    state: ListCell<HandleState>,
    refc: AtomicIsize,
    port_count: AtomicI32,
}

impl DeHandle {
    /// Allocate the handle for a new library load.
    // Port of erl_bif_ddll.c (load_driver_entry), OTP-29.1.1.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: ListCell::new(HandleState {
                library: 0,
                procs: None,
                flags: 0,
                status: Status::Ok,
                full_path: None,
                reload: None,
            }),
            refc: AtomicIsize::new(0),
            port_count: AtomicI32::new(0),
        })
    }

    /// `erts_ddll_increment_port_count`.
    pub fn increment_port_count(&self) {
        self.port_count.fetch_add(1, Ordering::Relaxed);
    }

    /// `erts_ddll_decrement_port_count`.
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

/// Install the linked-in drivers at `erts_init_io`, in driver table order.
// Port of erts/emulator/beam/io.c (erts_init_io, erts_add_driver_entry), OTP-29.1.1.
pub fn init_static_drivers(drivers: impl IntoIterator<Item = Arc<Driver>>) {
    raw::with_driver_entry_lock(|list| {
        for driver in drivers {
            list.insert(driver);
        }
    });
}

// Port of erts/emulator/beam/io.c (add_driver_entry, erts_add_driver_entry), OTP-29.1.1.
pub(crate) fn add_driver_entry(entry: *const ErlDrvEntry) {
    raw::with_driver_entry_lock(|list| {
        if let Ok((driver, init)) = Driver::linked(entry) {
            list.insert(Arc::clone(&driver));
            if !raw::init_driver(&driver, init) {
                list.unlink(&driver);
            }
        }
    });
}

// Port of erts/emulator/beam/io.c (remove_driver_entry), OTP-29.1.1.
pub(crate) fn remove_driver_entry(entry: usize) -> i32 {
    raw::with_driver_entry_lock(|list| {
        let Some(driver) = list.find(|driver| driver.entry_addr() == entry && entry != 0) else {
            return 0;
        };
        if driver.handle().is_some() {
            return -1;
        }
        list.unlink(&driver);
        1
    })
}

/// Intern the driver entry's C name using `init_driver`'s Latin-1 encoding.
// Port of io.c (init_driver) and erl_bif_ddll.c (mkatom), OTP-29.1.1.
pub fn driver_name_atom(name: &[u8]) -> arinsal_term::Atom {
    arinsal_term::global_atoms()
        .put(name, arinsal_term::AtomEncoding::Latin1, true)
        .expect("driver name atom")
}

impl DriverListWrite {
    /// Open the library, then add its driver to the head before running entry init.
    // Port of erts/emulator/beam/erl_bif_ddll.c (do_load_driver_entry) and
    // io.c (erts_add_driver_entry), OTP-29.1.1.
    pub fn load_driver_entry(
        &mut self,
        handle: &Arc<DeHandle>,
        path: &[u8],
        name: &[u8],
    ) -> Result<(), (i32, bool)> {
        let (driver, library, init) =
            Driver::load(path, name, Arc::clone(handle)).map_err(|error| (error, false))?;
        handle.refc.store(0, Ordering::Relaxed);
        handle.port_count.store(0, Ordering::Relaxed);
        let state = self.state_mut(handle);
        state.library = library;
        state.full_path = Some(path.to_owned());
        state.flags = 0;
        state.status = Status::Ok;

        self.insert(Arc::clone(&driver));
        if !raw::init_driver(&driver, init) {
            self.unlink(&driver);
            let state = self.state_mut(handle);
            state.full_path = None;
            state.library = 0;
            dl_close(library);
            return Err((ERL_DE_LOAD_ERROR_FAILED_INIT, true));
        }
        Ok(())
    }

    /// Unlink the entry for this exact handle, invoke finish, and close its library.
    // Port of erts/emulator/beam/erl_bif_ddll.c (do_unload_driver_entry), OTP-29.1.1.
    pub fn unload_driver_entry(&mut self, handle: &Arc<DeHandle>) -> arinsal_term::Atom {
        let driver = self
            .find(|driver| driver.handle().is_some_and(|dh| Arc::ptr_eq(dh, handle)))
            .expect("deferred unload owns a linked driver handle");
        self.unlink(&driver);
        let name = driver_name_atom(driver.name_bytes());
        driver.finish();
        let library = std::mem::take(&mut self.state_mut(handle).library);
        dl_close(library);
        name
    }
}
