//! Raw port data lock (`driver_pdl_*`) and Darwin main-thread pipe operations.
//!
//! Port of erts/emulator/beam/io.c (driver_pdl_*), erts/emulator/sys/unix/sys.c
//! (erts_sys_main_thread), and erts/emulator/beam/erl_drv_thread.c (erl_drv_steal_main_thread),
//! OTP-29.1.1.

use arinsal_alloc::ethread::ErtsMtx;
use arinsal_alloc::ethread::raw::{erts_mtx_lock, erts_mtx_unlock};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
#[cfg(target_os = "macos")]
use std::ffi::{c_int, c_void};
use std::pin::Pin;
use std::ptr::{self, NonNull};
#[cfg(debug_assertions)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicIsize, Ordering};

/// Port reference count and lock of `driver_pdl_create` (`struct erl_drv_port_data_lock`).
// Port of erts/emulator/beam/io.c:6674-6780 (struct erl_drv_port_data_lock), OTP-29.1.1.
pub(crate) struct PortDataLock {
    mtx: ErtsMtx,
    refc: AtomicIsize,
    #[cfg(debug_assertions)]
    locked: AtomicBool,
    /// `pdl->prt` with the port reference `driver_pdl_create` takes (`erts_port_inc_refc`),
    /// dropped when the lock is destroyed (io.c:6678 pdl_destroy).
    _port: crate::drv::PortRef,
}

const _: () = assert!(std::mem::align_of::<PortDataLock>() <= 8);

/// `driver_pdl_create` lock (`struct erl_drv_port_data_lock`).
// Port of erts/emulator/beam/io.c:6711 (driver_pdl_create), OTP-29.1.1.
pub(crate) fn pdl_new(port: crate::drv::PortRef) -> *mut PortDataLock {
    let bytes = std::mem::size_of::<PortDataLock>();
    let block = erts_alloc_fnf(ErtsAlcType::PORT_DATA_LOCK, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PORT_DATA_LOCK, bytes))
        .cast::<PortDataLock>();
    // SAFETY: `block` is a freshly allocated, properly aligned ERTS_ALC_T_PORT_DATA_LOCK block
    // that stays at a fixed address until `pdl_dec` drops and frees it.
    unsafe {
        block.as_ptr().write(PortDataLock {
            mtx: ErtsMtx::new(),
            refc: AtomicIsize::new(1),
            #[cfg(debug_assertions)]
            locked: AtomicBool::new(false),
            _port: port,
        });
    }
    block.as_ptr()
}

#[inline]
fn pdl<'a>(handle: *mut PortDataLock) -> Option<&'a PortDataLock> {
    crate::drv::mem::deref(handle.cast_const())
}

/// Port of io.c:6731 (driver_pdl_lock): take a reference, then the lock.
#[inline]
pub(crate) fn pdl_lock(handle: *mut PortDataLock) {
    if let Some(pdl) = pdl(handle) {
        pdl.refc.fetch_add(1, Ordering::AcqRel);
        // SAFETY: `PortDataLock` is allocated in place by `pdl_new` and never moved until
        // `refc` reaches 0; `pdl_unlock` releases the lock before decrementing `refc`.
        erts_mtx_lock(unsafe { Pin::new_unchecked(&pdl.mtx) });
        #[cfg(debug_assertions)]
        pdl.locked.store(true, Ordering::Relaxed);
    }
}

/// Port of io.c:6741 (driver_pdl_unlock): unlock, then drop the reference.
#[inline]
pub(crate) fn pdl_unlock(handle: *mut PortDataLock) {
    if let Some(pdl) = pdl(handle) {
        #[cfg(debug_assertions)]
        pdl.locked.store(false, Ordering::Relaxed);
        // SAFETY: caller holds this PortDataLock from a matching `pdl_lock` on this thread.
        unsafe { erts_mtx_unlock(Pin::new_unchecked(&pdl.mtx)) };
        pdl_dec(handle);
    }
}

/// `erts_lc_mtx_is_locked(&pdl->mtx)` of the lock checker: always true without it.
#[inline]
pub(crate) fn pdl_is_locked(handle: *mut PortDataLock) -> bool {
    #[cfg(debug_assertions)]
    {
        pdl(handle).is_some_and(|pdl| pdl.locked.load(Ordering::Relaxed))
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = handle;
        true
    }
}

/// A port data lock a linked-in driver created (`dd->blocking->pdl`), as `ErlDrvPDL`.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct PdlRef(*mut PortDataLock);

// SAFETY: the port keeps the lock alive while it has driver data (`prt->port_data_lock`
// holds a reference until erts_port_free), and the lock itself orders its users.
unsafe impl Send for PdlRef {}
// SAFETY: as for Send.
unsafe impl Sync for PdlRef {}

impl PdlRef {
    pub(crate) fn new(handle: *mut PortDataLock) -> Self {
        Self(handle)
    }

    /// `driver_pdl_lock`; dropping the guard is `driver_pdl_unlock`.
    pub(crate) fn lock(self) -> PdlGuard {
        pdl_lock(self.0);
        PdlGuard(self.0)
    }
}

/// A held `driver_pdl_lock`.
#[must_use]
pub(crate) struct PdlGuard(*mut PortDataLock);

impl Drop for PdlGuard {
    fn drop(&mut self) {
        pdl_unlock(self.0);
    }
}

#[inline]
pub(crate) fn pdl_refc(handle: *mut PortDataLock) -> isize {
    pdl(handle).map_or(0, |pdl| pdl.refc.load(Ordering::Acquire))
}

#[inline]
pub(crate) fn pdl_inc(handle: *mut PortDataLock) -> isize {
    pdl(handle).map_or(0, |pdl| pdl.refc.fetch_add(1, Ordering::AcqRel) + 1)
}

/// Port of io.c:6771 (driver_pdl_dec_refc): the last reference destroys the lock.
#[inline]
pub(crate) fn pdl_dec(handle: *mut PortDataLock) -> isize {
    let Some(pdl) = pdl(handle) else { return 0 };
    let left = pdl.refc.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: refc reached 0, so this thread exclusively owns `handle` from `pdl_new`.
        // Dropping in place destroys `mtx` (`erts_mtx_destroy`) and drops `_port`
        // (`erts_port_dec_refc`) before freeing the `ERTS_ALC_T_PORT_DATA_LOCK` block.
        unsafe {
            ptr::drop_in_place(handle);
            erts_free(
                ErtsAlcType::PORT_DATA_LOCK,
                NonNull::new_unchecked(handle.cast()),
            );
        }
    }
    left
}

#[cfg(target_os = "macos")]
type MainFunc = extern "C" fn(*mut c_void) -> *mut c_void;

#[cfg(target_os = "macos")]
static mut MAIN_PIPE: [c_int; 2] = [-1; 2];
#[cfg(target_os = "macos")]
static mut RESULT_PIPE: [c_int; 2] = [-1; 2];

/// Port of sys.c (initialize_darwin_main_thread_pipes), OTP-29.1.1.
#[cfg(target_os = "macos")]
pub(super) fn initialize() -> Result<(), c_int> {
    // SAFETY: initialization runs on the process main thread before the VM worker starts;
    // these descriptors are then immutable until the worker closes the request writer.
    unsafe {
        if libc::pipe(std::ptr::addr_of_mut!(MAIN_PIPE).cast()) < 0
            || libc::pipe(std::ptr::addr_of_mut!(RESULT_PIPE).cast()) < 0
        {
            return Err(*libc::__error());
        }
    }
    Ok(())
}

/// Port of sys.c (erts_sys_main_thread), OTP-29.1.1.
#[cfg(target_os = "macos")]
pub(super) fn park() -> ! {
    loop {
        // SAFETY: the main thread owns the read descriptors; the worker only writes requests.
        let (read_fd, result_fd) = unsafe { (MAIN_PIPE[0], RESULT_PIPE[1]) };
        // SAFETY: fd_set is a plain C bitset initialized immediately by FD_ZERO below.
        let mut read_set = unsafe { std::mem::zeroed::<libc::fd_set>() };
        // SAFETY: read_fd is a valid descriptor created by initialize.
        unsafe {
            libc::FD_ZERO(&mut read_set);
            // Darwin's FD_SET leaves a descriptor past FD_SETSIZE out of the set
            // (__darwin_check_fd_set), so select fails with EINVAL and the loop gives up the pipe
            // as sys.c does, for example when the emulator starts with over 1024 files open.
            if (read_fd as usize) < libc::FD_SETSIZE {
                libc::FD_SET(read_fd, &mut read_set);
            }
        }
        // SAFETY: select waits on the initialized pipe descriptor.
        let selected = unsafe {
            libc::select(
                read_fd + 1,
                &mut read_set,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if selected <= 0 {
            // SAFETY: libc exposes the calling thread's errno through __error on Darwin.
            if selected < 0 && unsafe { *libc::__error() } == libc::EINTR {
                continue;
            }
            break;
        }
        let mut func = std::mem::MaybeUninit::<MainFunc>::uninit();
        let mut arg: *mut c_void = std::ptr::null_mut();
        // SAFETY: request writes contain one callback pointer followed by one argument pointer,
        // matching erl_drv_steal_main_thread's two writes and the pipe's blocking semantics.
        let read_func = unsafe {
            libc::read(
                read_fd,
                func.as_mut_ptr().cast(),
                std::mem::size_of::<MainFunc>(),
            )
        };
        if read_func != std::mem::size_of::<MainFunc>() as isize {
            break;
        }
        // SAFETY: the read above initialized every byte of the function pointer.
        let func = unsafe { func.assume_init() };
        // SAFETY: follows a complete callback pointer in the same request stream.
        let read_arg = unsafe {
            libc::read(
                read_fd,
                std::ptr::addr_of_mut!(arg).cast(),
                std::mem::size_of::<*mut c_void>(),
            )
        };
        if read_arg != std::mem::size_of::<*mut c_void>() as isize {
            break;
        }
        let result = func(arg);
        // SAFETY: result pipe is read by erl_drv_stolen_main_thread_join.
        let _ = unsafe {
            libc::write(
                result_fd,
                std::ptr::from_ref(&result).cast(),
                std::mem::size_of_val(&result),
            )
        };
    }
    loop {
        // SAFETY: OTP falls back to select(0, ...) after the Darwin pipe loop ends, keeping
        // the process main thread parked until process termination.
        unsafe {
            libc::select(
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        }
    }
}

/// Port of erl_drv_thread.c (erl_drv_steal_main_thread), OTP-29.1.1.
#[cfg(target_os = "macos")]
pub(super) fn steal(func: MainFunc, arg: *mut c_void) -> c_int {
    // SAFETY: worker writes a fixed-size request to the pipe initialized before it started.
    unsafe {
        let fd = MAIN_PIPE[1];
        let _ = libc::write(
            fd,
            std::ptr::from_ref(&func).cast(),
            std::mem::size_of::<MainFunc>(),
        );
        let _ = libc::write(
            fd,
            std::ptr::from_ref(&arg).cast(),
            std::mem::size_of::<*mut c_void>(),
        );
        0
    }
}

/// Port of erl_drv_thread.c (erl_drv_stolen_main_thread_join), OTP-29.1.1.
#[cfg(target_os = "macos")]
pub(super) fn join(result: *mut *mut c_void) -> c_int {
    // SAFETY: join is called once for each submitted callback; the pipe carries its pointer result.
    unsafe {
        let mut dummy = std::ptr::null_mut();
        let output = if result.is_null() {
            &mut dummy
        } else {
            &mut *result
        };
        let _ = libc::read(
            RESULT_PIPE[0],
            std::ptr::addr_of_mut!(*output).cast(),
            std::mem::size_of::<*mut c_void>(),
        );
        0
    }
}
