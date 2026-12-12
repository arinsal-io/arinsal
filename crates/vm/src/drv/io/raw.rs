//! Port of erts/emulator/beam/io.c, OTP-29.1.1.
//! `driver_list`: `erts_driver_t` entries linked through raw pointers, the `DE_Handle`
//! pointers they carry, and the fields protected by `erts_driver_list_lock`.

use std::cell::UnsafeCell;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::num::NonZeroUsize;
use std::ops::{Deref, DerefMut};
use std::ptr::{self, NonNull};

use arinsal_alloc::ethread::EthrRwMutexReadGuard;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free};
use arinsal_drv::io::{self as driver_io, DriverListWriteGuard, erts_driver_list_lock};
use arinsal_thr_progress::InitOnceStatic;
use arinsal_thr_progress::ethread::{ErtsTsdKey, erts_tsd_get, erts_tsd_key_create, erts_tsd_set};

use super::{DeHandle, HandleState, ProcEntry, Status};
use crate::drv::ports::raw::PortMtx;
use crate::drv::{Driver, ERL_DE_ERROR_UNSPECIFIED, InitFn, ddll_error, dl_close, dl_open, dl_sym};

/// `erts_driver_t *`: a driver on `driver_list`, or one of the static drivers of
/// `erts_init_io`. A dynamically loaded driver is freed only by `ddll_no_more_references`
/// under the write lock, once its handle has no references: each port holds one from
/// `erts_open_driver` until `erts_port_free`. A driver added with `add_driver_entry` is freed
/// by `remove_driver_entry`, which its own driver calls when no port uses it.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct DriverPtr(NonZeroUsize);

impl DriverPtr {
    /// `erts_alloc(ERTS_ALC_T_DRIVER, sizeof(erts_driver_t))` with the fields `init_driver`
    /// sets.
    // Port of io.c (erts_add_driver_entry, init_driver), OTP-29.1.1.
    pub(super) fn alloc(driver: Driver) -> Self {
        const { assert!(align_of::<Driver>() <= align_of::<usize>()) };
        let allocation = erts_alloc(ErtsAlcType::DRIVER, size_of::<Driver>()).cast::<Driver>();
        // SAFETY: The allocator returned a fresh, word-aligned block of the driver's size.
        unsafe { allocation.write(driver) };
        Self(NonZeroUsize::new(allocation.as_ptr().expose_provenance()).unwrap())
    }

    /// A file-static driver initialized by `erts_init_io`.
    // Port of io.c (erts_init_io), OTP-29.1.1.
    pub(super) fn from_static(driver: &'static Driver) -> Self {
        Self(NonZeroUsize::new(ptr::from_ref(driver).expose_provenance()).unwrap())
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
    let allocation = NonNull::new(driver.as_ptr().cast_mut()).expect("live driver");
    // SAFETY: The caller unlinked the driver under the write lock, and no port or job holds
    // it: a dynamic driver's handle has no references, and a driver removed with
    // `remove_driver_entry` is no longer used by its own driver.
    let driver = unsafe { allocation.read() };
    if let Some(lock) = driver.lock {
        lock.destroy();
    }
    erts_free(ErtsAlcType::DRIVER, allocation.cast());
}

/// `drv->lock`, owned by the driver and borrowed by all its ports.
#[repr(transparent)]
pub(crate) struct DriverLock(NonZeroUsize);

impl DriverLock {
    // Port of io.c (init_driver), OTP-29.1.1.
    pub(crate) fn alloc(name: arinsal_term::Atom) -> Self {
        const { assert!(align_of::<PortMtx>() <= align_of::<usize>()) };
        let allocation =
            erts_alloc(ErtsAlcType::DRIVER_LOCK, size_of::<PortMtx>()).cast::<PortMtx>();
        // SAFETY: The fresh, word-aligned block has room for the mutex, which stays pinned.
        unsafe { allocation.write(PortMtx::new_driver(name)) };
        Self(NonZeroUsize::new(allocation.as_ptr().expose_provenance()).unwrap())
    }

    /// Address installed in `prt->lock` for a port that borrows its driver's mutex.
    // Port of io.c (create_port), OTP-29.1.1.
    pub(crate) fn as_ptr(&self) -> NonNull<PortMtx> {
        NonNull::new(ptr::with_exposed_provenance_mut(self.0.get())).unwrap()
    }

    // Port of io.c (erts_destroy_driver), OTP-29.1.1.
    fn destroy(self) {
        let allocation = self.as_ptr();
        // SAFETY: The owning driver is unlinked and no port or callback can use its mutex.
        unsafe { allocation.drop_in_place() };
        erts_free(ErtsAlcType::DRIVER_LOCK, allocation.cast());
    }
}

/// `DE_Handle *` of a dynamically loaded driver. It is allocated by `load_driver_entry`
/// and freed by `ddll_no_more_references` (or a failed load), always under the write lock.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct HandlePtr(NonZeroUsize);

impl HandlePtr {
    /// `erts_alloc(ERTS_ALC_T_DDLL_HANDLE, sizeof(DE_Handle))`.
    // Port of erl_bif_ddll.c (load_driver_entry), OTP-29.1.1.
    pub(crate) fn alloc(handle: DeHandle) -> Self {
        const { assert!(align_of::<DeHandle>() <= align_of::<usize>()) };
        let allocation =
            erts_alloc(ErtsAlcType::DDLL_HANDLE, size_of::<DeHandle>()).cast::<DeHandle>();
        // SAFETY: the allocator returned a fresh, word-aligned block of the handle's size.
        unsafe { allocation.write(handle) };
        Self(NonZeroUsize::new(allocation.as_ptr().expose_provenance()).unwrap())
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

/// Owning `DE_ProcEntry *` link in the driver handle's process list.
pub struct ProcEntryPtr(NonNull<ProcEntry>);

impl ProcEntryPtr {
    // Port of erts/emulator/beam/erl_bif_ddll.c (add_proc_loaded, add_monitor), OTP-29.1.1.
    pub(crate) fn alloc(entry: ProcEntry) -> Self {
        const { assert!(align_of::<ProcEntry>() <= align_of::<usize>()) };
        let allocation =
            erts_alloc(ErtsAlcType::DDLL_PROCESS, size_of::<ProcEntry>()).cast::<ProcEntry>();
        // SAFETY: the allocator returned a fresh, word-aligned block of the entry's size.
        unsafe { allocation.write(entry) };
        Self(allocation)
    }
}

impl Deref for ProcEntryPtr {
    type Target = ProcEntry;

    fn deref(&self) -> &ProcEntry {
        // SAFETY: this link owns the initialized entry for the duration of the borrow.
        unsafe { self.0.as_ref() }
    }
}

impl DerefMut for ProcEntryPtr {
    fn deref_mut(&mut self) -> &mut ProcEntry {
        // SAFETY: exclusive access to the owning link gives exclusive access to the entry.
        unsafe { self.0.as_mut() }
    }
}

impl Drop for ProcEntryPtr {
    // Port of erts/emulator/beam/erl_bif_ddll.c (notify_all, erts_ddll_proc_dead), OTP-29.1.1.
    fn drop(&mut self) {
        // SAFETY: the link owns this entry and releases it once.
        unsafe { self.0.drop_in_place() };
        erts_free(ErtsAlcType::DDLL_PROCESS, self.0.cast());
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
        if let Some(finish) = self.finish {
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

    fn read(&self) -> T
    where
        T: Copy,
    {
        // SAFETY: Callers in this module hold the driver list lock (read or write), so no
        // write runs concurrently. Legacy driver calls that bypass acquisition supply
        // serialization under their ABI contract. The read leaves no live reference.
        unsafe { *self.0.get() }
    }

    fn write(&self, value: T) {
        // SAFETY: The caller has exclusive access under the list lock or under the
        // serialization contract of a legacy driver ABI call. No reference is live.
        unsafe { *self.0.get() = value }
    }
}

// SAFETY: Rust callers access the cell through the driver list lock. The legacy driver
// ABI calls require the caller to serialize accesses when they bypass lock acquisition.
unsafe impl<T: Send + Sync> Sync for ListCell<T> {}

/// `erts_driver_t.next` and `.prev`.
#[derive(Default, Clone, Copy)]
#[repr(C)]
pub(crate) struct DriverLinks {
    next: Option<DriverPtr>,
    prev: Option<DriverPtr>,
}

/// `driver_list`: all drivers, static and dynamic.
static DRIVER_LIST: ListCell<Option<DriverPtr>> = ListCell::new(None);

static DRIVER_LIST_LOCK_STATUS_KEY: InitOnceStatic<ErtsTsdKey> = InitOnceStatic::new();
static DRIVER_LIST_LAST_ERROR_KEY: InitOnceStatic<ErtsTsdKey> = InitOnceStatic::new();

/// Initializes `erts_driver_list_lock` before the static drivers are listed.
// Port of io.c (erts_init_io: erts_rwmtx_init_opt of erts_driver_list_lock), OTP-29.1.1.
pub(crate) fn init_driver_list_lock() {
    driver_io::init_driver_list_lock();
    DRIVER_LIST_LOCK_STATUS_KEY.init(erts_tsd_key_create("erts_driver_list_lock_status_key"));
    DRIVER_LIST_LAST_ERROR_KEY.init(erts_tsd_key_create("erts_driver_list_last_error_key"));
}

/// Shared access to the driver list.
pub struct DriverListRead {
    _lock: EthrRwMutexReadGuard<'static>,
}

/// Exclusive access to the driver list. `None` represents the native driver ABI's
/// non-null status key, for which the caller must supply serialization.
pub struct DriverListWrite {
    pub(in crate::drv) lock: DriverListWriteGuard,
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
        lock: Some(erts_driver_list_lock().write()),
    }
}

// Port of io.c (erts_init_io, erts_add_driver_entry), OTP-29.1.1.
pub(super) fn set_driver_list_lock_status(locked: bool) {
    let status = ptr::without_provenance_mut(usize::from(locked));
    erts_tsd_set(*DRIVER_LIST_LOCK_STATUS_KEY.get(), status);
}

// Port of io.c:7341 (maybe_lock_driver_list), OTP-29.1.1.
pub(super) fn maybe_lock_driver_list() -> DriverListWrite {
    if erts_tsd_get(*DRIVER_LIST_LOCK_STATUS_KEY.get()).is_null() {
        driver_list_write()
    } else {
        DriverListWrite { lock: None }
    }
}

// Port of io.c:7626 (add_driver_entry), OTP-29.1.1.
pub(super) fn locked_driver_list() -> Option<DriverListWrite> {
    (!erts_tsd_get(*DRIVER_LIST_LOCK_STATUS_KEY.get()).is_null())
        .then_some(DriverListWrite { lock: None })
}

// Port of io.c:7351 (maybe_unlock_driver_list), OTP-29.1.1.
fn maybe_unlock_driver_list(list: DriverListWrite) {
    drop(list);
}

/// Add a linked-in entry from a driver. The entry's `init` result is ignored.
///
/// # Safety
/// `entry` names a live driver entry. If the status slot is non-null, the driver
/// must have serialized access to the list.
// Port of io.c:7626 (add_driver_entry), OTP-29.1.1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn add_driver_entry(entry: *mut c_void) {
    super::add_driver_entry(entry.cast());
}

/// Remove a linked-in driver entry.
///
/// # Safety
/// The driver no longer has users. If the status slot is non-null, the driver
/// must have serialized access to the list.
// Port of io.c:7684 (remove_driver_entry), OTP-29.1.1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn remove_driver_entry(entry: *mut c_void) -> c_int {
    super::remove_driver_entry(entry.cast())
}

// Port of io.c:7382 and :7402 (driver_dl_open, driver_dl_sym), OTP-29.1.1.
fn set_ddll_error(key: ErtsTsdKey, mut error: *mut c_int, code: c_int) {
    if error.is_null() {
        error = erts_alloc(ErtsAlcType::DDLL_ERRCODES, size_of::<c_int>())
            .cast::<c_int>()
            .as_ptr();
        erts_tsd_set(key, error.cast());
    }
    // SAFETY: the legacy driver caller must use an error slot containing either NULL or
    // its thread's live error allocation. The driver-init marker belongs to list recursion.
    unsafe { error.write(code) };
}

/// Open the DSO named by `path` and save a failure in the open-error slot.
///
/// # Safety
/// `path` is NUL terminated. Legacy driver calls that bypass acquisition must have
/// serialized access to the driver list and the system DDLL table.
// Port of io.c:7373 (driver_dl_open), OTP-29.1.1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn driver_dl_open(path: *mut c_char) -> *mut c_void {
    let key = *DRIVER_LIST_LAST_ERROR_KEY.get();
    let error = erts_tsd_get(key).cast::<c_int>();
    let mut list = maybe_lock_driver_list();
    // SAFETY: the driver supplies a live, NUL-terminated path.
    let path = unsafe { CStr::from_ptr(path) };
    let mut handle = 0;
    let code = dl_open(&mut list, path.to_bytes(), &mut handle);
    if code != super::super::ERL_DE_NO_ERROR {
        set_ddll_error(key, error, code);
    }
    maybe_unlock_driver_list(list);
    handle as *mut c_void
}

/// Look up a symbol, storing a failure through the lock-status key.
///
/// # Safety
/// `handle` is open and `name` is NUL terminated. Calls bypassing list acquisition must
/// have serialized DDLL access. On error the status slot must be NULL or an error pointer.
// Port of io.c:7393 (driver_dl_sym), OTP-29.1.1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn driver_dl_sym(handle: *mut c_void, name: *mut c_char) -> *mut c_void {
    let key = *DRIVER_LIST_LOCK_STATUS_KEY.get();
    let error = erts_tsd_get(key).cast::<c_int>();
    let mut list = maybe_lock_driver_list();
    // SAFETY: the driver supplies a live, NUL-terminated symbol name.
    let name = unsafe { CStr::from_ptr(name) };
    let mut symbol = ptr::null_mut();
    let code = dl_sym(&mut list, handle as usize, name, &mut symbol);
    if code != super::super::ERL_DE_NO_ERROR {
        set_ddll_error(key, error, code);
    }
    maybe_unlock_driver_list(list);
    symbol
}

/// Close the library.
///
/// # Safety
/// `handle` is open and no code from it is active. Calls bypassing list acquisition must
/// have serialized DDLL access.
// Port of io.c:7413 (driver_dl_close), OTP-29.1.1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn driver_dl_close(handle: *mut c_void) -> c_int {
    let mut list = maybe_lock_driver_list();
    let result = dl_close(&mut list, handle as usize);
    maybe_unlock_driver_list(list);
    result
}

/// Translate the error code from the lock-status slot for the calling thread.
///
/// # Safety
/// A non-null status slot must be an error pointer. Calls bypassing list acquisition
/// must have serialized DDLL access.
// Port of io.c:7422 (driver_dl_error), OTP-29.1.1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn driver_dl_error() -> *mut c_char {
    let error = erts_tsd_get(*DRIVER_LIST_LOCK_STATUS_KEY.get()).cast::<c_int>();
    let list = maybe_lock_driver_list();
    let code = if error.is_null() {
        ERL_DE_ERROR_UNSPECIFIED
    } else {
        // SAFETY: the caller supplies a live integer error slot for this read.
        unsafe { error.read() }
    };
    let result = ddll_error(&list, code).as_ptr().cast_mut();
    maybe_unlock_driver_list(list);
    result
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
    /// Index of `text` in the Unix DDLL error table, appended when new.
    #[cfg(test)]
    fn find_errcode(&mut self, text: &CStr) -> c_int {
        // SAFETY: the driver list write lock serializes access to the error table.
        unsafe { arinsal_drv::erl_unix_sys_ddll::raw::find_errcode(text, None) }
    }

    /// The Unix loader's error string at `index`.
    pub(crate) fn errcode(&self, index: usize) -> Option<&'static CStr> {
        // SAFETY: the driver list write lock serializes access to the error table.
        unsafe { arinsal_drv::erl_unix_sys_ddll::raw::errcode(index) }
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
    pub(super) fn restore_head_after_failed_init(&mut self, driver: DriverPtr) {
        let next = self.next(driver);
        DRIVER_LIST.write(next);
        if let Some(next) = next {
            next.links.write(DriverLinks {
                prev: None,
                ..next.links.read()
            });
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

#[cfg(test)]
mod tests {
    use super::driver_list_write;
    use std::ffi::CString;

    // Port of erl_unix_sys_ddll.c (find_errcode, erts_sys_ddll_error), OTP-29.1.1.
    #[test]
    fn driver_ddll_error_table_preserves_bytes_and_indices_after_growth() {
        let _scheduler = crate::boot::test_scheduler_unstarted(1);
        let mut list = driver_list_write();
        let first = c"loader error \xff";
        let index = list.find_errcode(first);
        let original = list.errcode(index as usize).expect("stored error");
        for number in 1..=12 {
            let text = CString::new(format!("loader error {number}")).unwrap();
            assert_eq!(list.find_errcode(&text), index + number);
            assert_eq!(
                list.errcode((index + number) as usize),
                Some(text.as_c_str())
            );
        }
        assert_eq!(original, first);
        assert_eq!(list.find_errcode(first), index);
        assert_eq!(list.errcode((index + 13) as usize), None);
    }
}
