//! Port of erts/emulator/beam/io.c, OTP-29.1.1.
//! `driver_list`: `erts_driver_t` entries linked through raw pointers, the `DE_Handle`
//! pointers they carry, and the fields protected by `erts_driver_list_lock`.

use std::cell::{Cell, UnsafeCell};
use std::ffi::{CStr, CString};
use std::num::NonZeroUsize;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use arinsal_alloc::ethread::{
    ErtsRwMtx, EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexReadGuard, EthrRwMutexType,
    EthrRwMutexWriteGuard,
};

use super::{DeHandle, HandleState, Status};
use crate::drv::{Driver, InitFn};

/// The address of a boxed value, its provenance exposed so that the pointer can be
/// shared between threads as `erts_alloc` memory is.
fn expose<T>(value: T) -> NonZeroUsize {
    let ptr = Box::into_raw(Box::new(value));
    NonZeroUsize::new(ptr.expose_provenance()).expect("a box is not at address zero")
}

/// `erts_driver_t *`: a driver on `driver_list`, or one of the static drivers of
/// `erts_init_io`. A dynamically loaded driver is freed only by `ddll_no_more_references`
/// under the write lock, once its handle has no references: each port holds one from
/// `erts_open_driver` until `erts_port_free`. A driver added with `add_driver_entry` is freed
/// by `remove_driver_entry`, which its own driver calls when no port uses it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DriverPtr(NonZeroUsize);

impl DriverPtr {
    /// `erts_alloc(ERTS_ALC_T_DRIVER, sizeof(erts_driver_t))` with the fields `init_driver`
    /// sets.
    // Port of io.c (erts_add_driver_entry, init_driver), OTP-29.1.1.
    pub(super) fn alloc(driver: Driver) -> Self {
        Self(expose(driver))
    }

    /// Address identity, as erts compares `erts_driver_t *`.
    pub fn as_ptr(self) -> *const Driver {
        std::ptr::with_exposed_provenance(self.0.get())
    }
}

impl Deref for DriverPtr {
    type Target = Driver;

    fn deref(&self) -> &Driver {
        // SAFETY: A driver pointer is taken from the list under its lock, from a static
        // driver, or from a port; whoever keeps it beyond the lock holds a DDLL reference
        // (a port, an async job) that keeps `ddll_no_more_references` from freeing it.
        unsafe { &*self.as_ptr() }
    }
}

/// `erts_destroy_driver`: free a driver that is no longer on the list.
// Port of io.c (erts_destroy_driver), OTP-29.1.1.
pub(super) fn erts_destroy_driver(driver: DriverPtr) {
    // SAFETY: The caller unlinked the driver under the write lock, and no port or job holds
    // it: a dynamic driver's handle has no references, and a driver removed with
    // `remove_driver_entry` is no longer used by its own driver.
    drop(unsafe { Box::from_raw(driver.as_ptr().cast_mut()) });
}

/// `DE_Handle *` of a dynamically loaded driver. It is allocated by `load_driver_entry`
/// and freed by `ddll_no_more_references` (or a failed load), always under the write lock.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct HandlePtr(NonZeroUsize);

impl HandlePtr {
    /// `erts_alloc(ERTS_ALC_T_DDLL_HANDLE, sizeof(DE_Handle))`.
    // Port of erl_bif_ddll.c (load_driver_entry), OTP-29.1.1.
    pub(crate) fn alloc(handle: DeHandle) -> Self {
        Self(expose(handle))
    }

    /// The allocation, for `erts_free(ERTS_ALC_T_DDLL_HANDLE, dh)`.
    pub(crate) fn as_ptr(self) -> *mut DeHandle {
        std::ptr::with_exposed_provenance_mut(self.0.get())
    }

    /// The handle passed through a misc op argument (`void *vdh`).
    pub(crate) fn addr(self) -> usize {
        self.0.get()
    }

    /// The handle from a misc op argument made by [`HandlePtr::addr`].
    pub(crate) fn from_addr(addr: usize) -> Self {
        Self(NonZeroUsize::new(addr).expect("misc op argument names a handle"))
    }
}

impl Deref for HandlePtr {
    type Target = DeHandle;

    fn deref(&self) -> &DeHandle {
        // SAFETY: The handle outlives its driver and every reference counted in `refc`; it
        // is freed only by `ddll_no_more_references` once `refc` is zero, under the write
        // lock, and the holders of a handle pointer hold the lock or a reference.
        unsafe { &*self.as_ptr() }
    }
}

// Port of io.c (init_driver), OTP-29.1.1.
pub(super) fn call_init(init: InitFn) -> i32 {
    // SAFETY: The newly listed entry is valid and its driver library is loaded.
    unsafe { init() }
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

/// `erts_driver_t fd_driver`, `spawn_driver` and `forker_driver` of io.c: set up by
/// `erts_init_io` and never on `driver_list`.
pub(crate) struct StaticDriver(AtomicUsize);

impl StaticDriver {
    pub(crate) const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }

    pub(super) fn set(&self, driver: DriverPtr) {
        let old = self.0.swap(driver.0.get(), Ordering::Release);
        assert_eq!(old, 0, "erts_init_io sets each static driver once");
    }

    /// The driver, after `erts_init_io`.
    pub(crate) fn get(&self) -> DriverPtr {
        DriverPtr(
            NonZeroUsize::new(self.0.load(Ordering::Acquire))
                .expect("erts_init_io has initialized the static drivers"),
        )
    }
}

pub(crate) struct ListCell<T>(UnsafeCell<T>);

impl<T> ListCell<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self(UnsafeCell::new(value))
    }

    fn read(&self) -> T
    where
        T: Copy,
    {
        // SAFETY: Callers in this module hold the driver list lock (read or write), so no
        // write runs concurrently, and no reference to the contents outlives the copy.
        unsafe { *self.0.get() }
    }

    fn write(&self, value: T) {
        // SAFETY: Callers in this module hold the write lock (or run within the thread's
        // own driver-entry write lock), and no reference to the contents is live.
        unsafe { *self.0.get() = value }
    }
}

// SAFETY: All accesses to the cell's contents go through the driver list lock.
unsafe impl<T: Send + Sync> Sync for ListCell<T> {}

/// `erts_driver_t.next` and `.prev`.
#[derive(Default, Clone, Copy)]
pub(crate) struct DriverLinks {
    next: Option<DriverPtr>,
    prev: Option<DriverPtr>,
}

static ERTS_DRIVER_LIST_LOCK: OnceLock<ErtsRwMtx> = OnceLock::new();
/// `errcodes` / `num_errcodes` of erl_unix_sys_ddll.c. Every reader and writer runs under
/// `erts_driver_list_lock` (`do_load_driver_entry` and `format_error_int` under
/// `lock_drv_list`, `driver_dl_*` under `maybe_lock_driver_list`), so the table is reached
/// through [`DriverListWrite`] only. The strings are never freed, as `my_strdup` ones.
static DDLL_ERRCODES: ListCell<Vec<&'static CStr>> = ListCell::new(Vec::new());
/// `driver_list`: all drivers, static and dynamic.
static DRIVER_LIST: ListCell<Option<DriverPtr>> = ListCell::new(None);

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
pub(crate) fn with_driver_entry_lock<R>(f: impl FnOnce(&mut DriverListWrite) -> R) -> R {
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

/// The fields of a handle protected by the list lock, for a caller that holds it.
fn handle_state<'a>(handle: HandlePtr) -> &'a HandleState {
    // SAFETY: The caller holds the list lock and ties the result to its guard; writes
    // need the write guard borrowed exclusively (`DriverListWrite::state_mut`).
    unsafe { &*(*handle.as_ptr()).state.0.get() }
}

impl DriverListRead {
    /// Find a name in list order, excluding handles forced down for unload or reload.
    // Port of io.c (erts_open_driver) and erl_bif_ddll.c (erts_ddll_driver_ok).
    pub fn find_driver(&self, name: &[u8]) -> Option<DriverPtr> {
        let mut cursor = DRIVER_LIST.read();
        while let Some(driver) = cursor {
            if driver.name_bytes() == name && self.driver_ok(&driver) {
                return Some(driver);
            }
            cursor = driver.links.read().next;
        }
        None
    }

    /// Whether this driver is available for a new port.
    // Port of erl_bif_ddll.c (erts_ddll_driver_ok), OTP-29.1.1.
    pub fn driver_ok(&self, driver: &Driver) -> bool {
        driver.handle().is_none_or(|handle| {
            !matches!(
                handle_state(handle).status,
                Status::ForceUnload | Status::ForceReload
            )
        })
    }
}

impl DriverListWrite {
    /// Index of `text` in `errcodes`, appended when new.
    // Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (find_errcode), OTP-29.1.1.
    pub(crate) fn find_errcode(&mut self, text: &str) -> usize {
        // SAFETY: `&mut self` is the write lock (or the thread's own recursive hold of it);
        // no other reference to `errcodes` is live.
        let codes = unsafe { &mut *DDLL_ERRCODES.0.get() };
        if let Some(index) = codes.iter().position(|s| s.to_bytes() == text.as_bytes()) {
            return index;
        }
        let text = CString::new(text).expect("dlerror text has no NUL");
        codes.push(Box::leak(text.into_boxed_c_str()));
        codes.len() - 1
    }

    /// `errcodes[index]`, or `None` past `num_errcodes`.
    // Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_error), OTP-29.1.1.
    pub(crate) fn errcode(&self, index: usize) -> Option<&'static CStr> {
        // SAFETY: `&self` is the write lock or a recursive hold of it, so no writer runs.
        unsafe { &*DDLL_ERRCODES.0.get() }.get(index).copied()
    }

    /// Current head of the driver list.
    pub fn first(&self) -> Option<DriverPtr> {
        DRIVER_LIST.read()
    }

    /// Next driver in the list.
    pub fn next(&self, driver: DriverPtr) -> Option<DriverPtr> {
        driver.links.read().next
    }

    /// The first driver matching the predicate, in list order.
    pub fn find(&self, mut predicate: impl FnMut(&Driver) -> bool) -> Option<DriverPtr> {
        let mut cursor = self.first();
        while let Some(driver) = cursor {
            if predicate(&driver) {
                return Some(driver);
            }
            cursor = self.next(driver);
        }
        None
    }

    /// Read the fields of the handle protected by the list lock. Recursive driver-entry
    /// operations only touch links and never reach a handle's protected fields.
    pub fn state(&self, handle: HandlePtr) -> &HandleState {
        handle_state(handle)
    }

    /// Update the fields of the handle protected by the write lock.
    pub fn state_mut(&mut self, handle: HandlePtr) -> &mut HandleState {
        // SAFETY: The write guard is borrowed exclusively. The recursive driver-entry
        // operations cannot obtain a reference to a handle's protected fields.
        unsafe { &mut *(*handle.as_ptr()).state.0.get() }
    }

    // Port of io.c (erts_add_driver_entry), OTP-29.1.1.
    pub(super) fn insert(&mut self, driver: DriverPtr) {
        let head = DRIVER_LIST.read();
        if let Some(next) = head {
            next.links.write(DriverLinks {
                prev: Some(driver),
                ..next.links.read()
            });
        }
        driver.links.write(DriverLinks {
            next: head,
            prev: None,
        });
        DRIVER_LIST.write(Some(driver));
    }

    /// `driver_list = dp->next` after the `init` of `dp` failed: the entries that `init`
    /// added in front of it leave the list with it.
    // Port of io.c (erts_add_driver_entry), OTP-29.1.1.
    pub(super) fn pop_through(&mut self, driver: DriverPtr) {
        while let Some(head) = self.first() {
            self.unlink(head);
            if head == driver {
                break;
            }
        }
    }

    // Port of io.c (remove_driver_entry) and erl_bif_ddll.c (do_unload_driver_entry).
    pub(super) fn unlink(&mut self, driver: DriverPtr) {
        let DriverLinks { next, prev } = driver.links.read();
        match prev {
            None => DRIVER_LIST.write(next),
            Some(prev) => prev.links.write(DriverLinks {
                next,
                ..prev.links.read()
            }),
        }
        if let Some(next) = next {
            next.links.write(DriverLinks {
                prev,
                ..next.links.read()
            });
        }
    }
}
