//! Port of erts/emulator/beam/io.c, OTP-29.1.1.
//! Intrusive driver links and DDLL fields protected by `erts_driver_list_lock`.

use std::cell::{Cell, UnsafeCell};
use std::pin::Pin;
use std::sync::{Arc, OnceLock, Weak};

use arinsal_alloc::ethread::{
    ErtsRwMtx, EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexReadGuard, EthrRwMutexType,
    EthrRwMutexWriteGuard,
};

use super::{DeHandle, HandleState, Status};
use crate::drv::{Driver, InitFn};

// Port of io.c (init_driver), OTP-29.1.1.
pub(super) fn init_driver(driver: &Driver, init: Option<InitFn>) -> bool {
    super::driver_name_atom(driver.name_bytes());
    init.is_none_or(|init| {
        // SAFETY: The newly listed entry is valid and its driver library is loaded.
        unsafe { init() == 0 }
    })
}

impl Driver {
    // Port of erl_bif_ddll.c (do_unload_driver_entry), OTP-29.1.1.
    pub(super) fn finish(&self) {
        if let Some(finish) = self.callbacks.finish {
            // SAFETY: The library is still loaded and all running callbacks have ended.
            unsafe { finish() };
        }
    }
}

pub(crate) struct ListCell<T>(UnsafeCell<T>);

impl<T> ListCell<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self(UnsafeCell::new(value))
    }

    fn get(&self) -> *mut T {
        self.0.get()
    }
}

// SAFETY: All accesses to the cell's contents go through the driver list lock.
unsafe impl<T: Send + Sync> Sync for ListCell<T> {}

#[derive(Default)]
pub(crate) struct DriverLinks {
    next: Option<Arc<Driver>>,
    prev: Weak<Driver>,
}

static ERTS_DRIVER_LIST_LOCK: OnceLock<ErtsRwMtx> = OnceLock::new();
static DRIVER_LIST: ListCell<Option<Arc<Driver>>> = ListCell::new(None);

thread_local! {
    static DRIVER_LIST_LOCK_STATUS: Cell<bool> = const { Cell::new(false) };
}

/// Initializes `erts_driver_list_lock` before the static drivers are listed.
// Port of io.c (erts_init_io: erts_rwmtx_init_opt of erts_driver_list_lock), OTP-29.1.1.
pub(crate) fn init_driver_list_lock() {
    let lock = ErtsRwMtx::with_options(EthrRwMutexOptions {
        kind: EthrRwMutexType::ExtremelyFrequentRead,
        lived: EthrRwMutexLived::Long,
        ..Default::default()
    });
    assert!(ERTS_DRIVER_LIST_LOCK.set(lock).is_ok());
}

fn erts_driver_list_lock() -> Pin<&'static ErtsRwMtx> {
    Pin::static_ref(
        ERTS_DRIVER_LIST_LOCK
            .get()
            .expect("erts_init_io has initialized the driver list lock"),
    )
}

/// Shared access to the driver list.
pub struct DriverListRead {
    _lock: EthrRwMutexReadGuard<'static>,
}

/// Exclusive access to the driver list.
pub struct DriverListWrite {
    _lock: Option<EthrRwMutexWriteGuard<'static>>,
}

/// Acquire `erts_driver_list_lock` for reading.
pub fn driver_list_read() -> DriverListRead {
    DriverListRead {
        _lock: erts_driver_list_lock().read(),
    }
}

/// Acquire `erts_driver_list_lock` for writing.
pub fn driver_list_write() -> DriverListWrite {
    DriverListWrite {
        _lock: Some(erts_driver_list_lock().write()),
    }
}

// Port of io.c (driver_list_lock_status_key, erts_add_driver_entry, remove_driver_entry).
pub(super) fn with_driver_entry_lock<R>(f: impl FnOnce(&mut DriverListWrite) -> R) -> R {
    DRIVER_LIST_LOCK_STATUS.with(|status| {
        if status.get() {
            return f(&mut DriverListWrite { _lock: None });
        }
        let mut list = driver_list_write();
        status.set(true);
        let result = f(&mut list);
        status.set(false);
        result
    })
}

impl DriverListRead {
    /// Find a name in list order, excluding handles forced down for unload or reload.
    // Port of io.c (erts_open_driver) and erl_bif_ddll.c (erts_ddll_driver_ok).
    pub fn find_driver(&self, name: &str) -> Option<Arc<Driver>> {
        // SAFETY: The read guard protects the list and each handle's status.
        unsafe {
            let mut cursor = &*DRIVER_LIST.get();
            while let Some(driver) = cursor {
                if driver.name_bytes() == name.as_bytes() && self.driver_ok(driver) {
                    return Some(Arc::clone(driver));
                }
                cursor = &(*driver.links.get()).next;
            }
        }
        None
    }

    /// Whether this driver is available for a new port.
    // Port of erl_bif_ddll.c (erts_ddll_driver_ok), OTP-29.1.1.
    pub fn driver_ok(&self, driver: &Driver) -> bool {
        driver.handle().is_none_or(|handle| {
            // SAFETY: The read guard prevents writes to the handle's protected fields.
            let status = unsafe { (*handle.state.get()).status };
            !matches!(status, Status::ForceUnload | Status::ForceReload)
        })
    }
}

impl DriverListWrite {
    /// Current head of the driver list.
    pub fn first(&self) -> Option<Arc<Driver>> {
        // SAFETY: The write guard protects the list head.
        unsafe { (*DRIVER_LIST.get()).clone() }
    }

    /// Next driver in the list.
    pub fn next(&self, driver: &Driver) -> Option<Arc<Driver>> {
        // SAFETY: The write guard protects the driver's links.
        unsafe { (*driver.links.get()).next.clone() }
    }

    /// The first driver matching the predicate, in list order.
    pub fn find(&self, mut predicate: impl FnMut(&Driver) -> bool) -> Option<Arc<Driver>> {
        let mut cursor = self.first();
        while let Some(driver) = cursor {
            if predicate(&driver) {
                return Some(driver);
            }
            cursor = self.next(&driver);
        }
        None
    }

    /// Read the fields of the handle protected by the list lock.
    pub fn state<'a>(&'a self, handle: &'a DeHandle) -> &'a HandleState {
        // SAFETY: Ordinary write guards are unique; recursive driver-entry operations
        // only touch links and send no references to the protected handle fields.
        unsafe { &*handle.state.get() }
    }

    /// Update the fields of the handle protected by the write lock.
    pub fn state_mut<'a>(&'a mut self, handle: &'a DeHandle) -> &'a mut HandleState {
        // SAFETY: The write guard is borrowed exclusively. The recursive driver-entry
        // operations cannot obtain a reference to a handle's protected fields.
        unsafe { &mut *handle.state.get() }
    }

    // Port of io.c (erts_add_driver_entry), OTP-29.1.1.
    pub(super) fn insert(&mut self, driver: Arc<Driver>) {
        // SAFETY: The write guard (or the thread's enclosing driver-entry write lock)
        // protects the head and links; no references to them survive a list operation.
        unsafe {
            let head = &mut *DRIVER_LIST.get();
            if let Some(next) = head.as_ref() {
                (*next.links.get()).prev = Arc::downgrade(&driver);
            }
            (*driver.links.get()).next = head.take();
            *head = Some(driver);
        }
    }

    // Port of io.c (remove_driver_entry), OTP-29.1.1.
    pub(super) fn unlink(&mut self, driver: &Driver) {
        // SAFETY: The write guard protects every link. The caller retains the removed
        // driver for the duration of this operation.
        unsafe {
            let next = (*driver.links.get()).next.take();
            let prev = std::mem::take(&mut (*driver.links.get()).prev);
            if let Some(next) = next.as_ref() {
                (*next.links.get()).prev = prev.clone();
            }
            if let Some(prev) = prev.upgrade() {
                (*prev.links.get()).next = next;
            } else {
                *DRIVER_LIST.get() = next;
            }
        }
    }
}
