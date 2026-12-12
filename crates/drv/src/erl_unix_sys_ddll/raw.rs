//! Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c, OTP-29.1.1.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::{self, NonNull};

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free, erts_realloc};

use super::{ERL_DE_DYNAMIC_ERROR_OFFSET, ERL_DE_ERROR_UNSPECIFIED, ERL_DE_NO_ERROR};
use crate::io::{DriverListWriteGuard, erts_driver_list_lock};

// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (errcodes, num_errcodes,
// num_errcodes_allocated), OTP-29.1.1. The driver list lock serializes access.
static mut ERRCODES: *mut *const c_char = ptr::null_mut();
static mut NUM_ERRCODES: c_int = 0;
static mut NUM_ERRCODES_ALLOCATED: c_int = 0;

/// `ErtsSysDdllError` carries a caller-owned diagnostic.
#[derive(Debug)]
pub struct ErtsSysDdllError {
    str: *const c_char,
}

// SAFETY: the descriptor uniquely owns the diagnostic's allocator block.
unsafe impl Send for ErtsSysDdllError {}

impl Default for ErtsSysDdllError {
    fn default() -> Self {
        Self { str: ptr::null() }
    }
}

impl ErtsSysDdllError {
    /// The copied loader diagnostic, if a loader call reported an error.
    pub fn text(&self) -> Option<&CStr> {
        // SAFETY: this descriptor owns the terminated string until the next write or drop.
        unsafe { self.str.as_ref().map(|_| CStr::from_ptr(self.str)) }
    }
}

impl Drop for ErtsSysDdllError {
    fn drop(&mut self) {
        erts_sys_ddll_free_error(self);
    }
}

// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_free_error), OTP-29.1.1.
fn erts_sys_ddll_free_error(err: &mut ErtsSysDdllError) {
    if let Some(text) = NonNull::new(err.str.cast_mut()) {
        erts_free(ErtsAlcType::DDLL_TMP_BUF, text.cast());
        err.str = ptr::null();
    }
}

fn dlerror() -> *mut c_char {
    // SAFETY: dlerror operates on the calling thread's loader state.
    unsafe { libc::dlerror() }
}

/// Appends the Unix library extension and opens it.
///
/// # Safety
/// The caller holds the driver list write lock when `err` is absent.
// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_open), OTP-29.1.1.
pub unsafe fn erts_sys_ddll_open(
    full_name: &[u8],
    handle: &mut *mut c_void,
    err: Option<&mut ErtsSysDdllError>,
) -> c_int {
    let extension = c".so".to_bytes_with_nul();
    let dlname = erts_alloc(ErtsAlcType::TMP, full_name.len() + extension.len());
    let path = dlname.as_ptr();
    // SAFETY: the fresh allocation holds the name and extension including its NUL.
    let path = unsafe {
        ptr::copy_nonoverlapping(full_name.as_ptr(), path, full_name.len());
        ptr::copy_nonoverlapping(
            extension.as_ptr(),
            path.add(full_name.len()),
            extension.len(),
        );
        CStr::from_ptr(path.cast())
    };
    // SAFETY: inherited from this function's caller.
    let code = unsafe { erts_sys_ddll_open_noext(path, handle, err) };
    erts_free(ErtsAlcType::TMP, dlname);
    code
}

/// Opens a NUL-terminated library name as given.
///
/// # Safety
/// The caller holds the driver list write lock when `err` is absent.
// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_open_noext), OTP-29.1.1.
pub unsafe fn erts_sys_ddll_open_noext(
    path: &CStr,
    handle: &mut *mut c_void,
    err: Option<&mut ErtsSysDdllError>,
) -> c_int {
    dlerror();
    // SAFETY: path is a NUL-terminated name.
    let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    *handle = library;
    if !library.is_null() {
        return ERL_DE_NO_ERROR;
    }
    let diagnostic = dlerror();
    // SAFETY: failed dlopen sets the thread's diagnostic until the next loader call.
    let mut text = unsafe { CStr::from_ptr(diagnostic) };
    if err.is_none()
        && let Some(mut rest) = text.to_bytes_with_nul().strip_prefix(path.to_bytes())
    {
        while let [b':' | b' ', tail @ ..] = rest {
            rest = tail;
        }
        if rest[0] != 0 {
            // SAFETY: rest is a nonempty suffix of the loader's NUL-terminated string.
            text = unsafe { CStr::from_ptr(rest.as_ptr().cast()) };
        }
    }
    // SAFETY: callers without an error descriptor hold the driver list write lock.
    ERL_DE_DYNAMIC_ERROR_OFFSET - unsafe { find_errcode(text, err) }
}

/// Looks up a symbol, writing the address only on success.
///
/// # Safety
/// The handle is live. The caller holds the driver list write lock when `err` is absent.
// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_sym2), OTP-29.1.1.
pub unsafe fn erts_sys_ddll_sym2(
    handle: *mut c_void,
    name: &CStr,
    function: &mut *mut c_void,
    err: Option<&mut ErtsSysDdllError>,
) -> c_int {
    dlerror();
    // SAFETY: the caller keeps the handle live and name is NUL terminated.
    let symbol = unsafe { libc::dlsym(handle, name.as_ptr()) };
    let diagnostic = dlerror();
    if diagnostic.is_null() {
        *function = symbol;
        return ERL_DE_NO_ERROR;
    }
    // SAFETY: this is the thread-local diagnostic from dlsym.
    let text = unsafe { CStr::from_ptr(diagnostic) };
    // SAFETY: callers without an error descriptor hold the driver list write lock.
    ERL_DE_DYNAMIC_ERROR_OFFSET - unsafe { find_errcode(text, err) }
}

/// Resolves `nif_init` or its alternate object symbol spelling.
///
/// # Safety
/// The handle is live.
// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_load_nif_init), OTP-29.1.1.
pub unsafe fn erts_sys_ddll_load_nif_init(
    handle: *mut c_void,
    init: &mut *mut c_void,
    err: &mut ErtsSysDdllError,
) -> c_int {
    // SAFETY: the caller keeps the handle live.
    let status = unsafe { erts_sys_ddll_sym2(handle, c"nif_init", init, Some(err)) };
    if status == ERL_DE_NO_ERROR {
        return status;
    }
    // SAFETY: the handle stays live through the alternate symbol lookup.
    unsafe { erts_sys_ddll_sym2(handle, c"_nif_init", init, Some(err)) }
}

/// Closes the library and returns the system DDLL status.
///
/// # Safety
/// The handle owns a loader reference and no code relies on that reference after close.
/// A supplied `driver_list_write` represents exclusive access to the driver list.
// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_close2), OTP-29.1.1.
pub unsafe fn erts_sys_ddll_close2(
    handle: *mut c_void,
    err: Option<&mut ErtsSysDdllError>,
    driver_list_write: Option<&DriverListWriteGuard>,
) -> c_int {
    dlerror();
    // SAFETY: the caller transfers a live dlopen reference.
    if unsafe { libc::dlclose(handle) } == 0 {
        return ERL_DE_NO_ERROR;
    }
    let diagnostic = dlerror();
    // A NIF close shares the error table with drivers. Take its lock after dlclose,
    // which can run library destructors.
    let _lock =
        (err.is_none() && driver_list_write.is_none()).then(|| erts_driver_list_lock().write());
    if diagnostic.is_null() {
        // SAFETY: a shared diagnostic is stored under the driver list write lock.
        unsafe { find_errcode(c"unspecified error", err) };
        return ERL_DE_ERROR_UNSPECIFIED;
    }
    // SAFETY: this is the thread-local diagnostic from dlclose.
    let text = unsafe { CStr::from_ptr(diagnostic) };
    // SAFETY: a shared diagnostic is stored under the driver list write lock.
    ERL_DE_DYNAMIC_ERROR_OFFSET - unsafe { find_errcode(text, err) }
}

/// Calls the Unix NIF or driver initializer.
///
/// # Safety
/// The function is a resolved initializer with the Unix ABI, in a live library.
// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_call_init), OTP-29.1.1.
pub unsafe fn erts_sys_ddll_call_init(function: *mut c_void) -> *mut c_void {
    // SAFETY: the caller supplies the initializer with this signature.
    let init: unsafe extern "C" fn() -> *mut c_void = unsafe { std::mem::transmute(function) };
    // SAFETY: the library stays loaded through the call.
    unsafe { init() }
}

// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (my_strdup_in), OTP-29.1.1.
fn my_strdup_in(allocation_type: ErtsAlcType, text: &CStr) -> *const c_char {
    let source = text.to_bytes_with_nul();
    let dst = erts_alloc(allocation_type, source.len()).as_ptr();
    // SAFETY: the new block holds all the bytes of the string, including the NUL.
    unsafe { ptr::copy_nonoverlapping(source.as_ptr(), dst, source.len()) };
    dst.cast()
}

/// Copy a loader diagnostic to the caller's descriptor or return its global error index.
///
/// # Safety
/// The caller holds the driver list write lock when `err` is absent.
// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (find_errcode), OTP-29.1.1.
pub unsafe fn find_errcode(text: &CStr, err: Option<&mut ErtsSysDdllError>) -> c_int {
    if let Some(err) = err {
        erts_sys_ddll_free_error(err);
        err.str = my_strdup_in(ErtsAlcType::DDLL_TMP_BUF, text);
        return 0;
    }
    // SAFETY: The list write lock or the legacy caller's serialization gives exclusive
    // access. The first NUM_ERRCODES slots point to permanent C strings, and the table
    // has NUM_ERRCODES_ALLOCATED slots. No reference into the table survives reallocation.
    unsafe {
        for index in 0..NUM_ERRCODES {
            if CStr::from_ptr(ERRCODES.add(index as usize).read()) == text {
                return index;
            }
        }
        if NUM_ERRCODES == NUM_ERRCODES_ALLOCATED {
            NUM_ERRCODES_ALLOCATED += 10;
            let bytes = NUM_ERRCODES_ALLOCATED as usize * size_of::<*const c_char>();
            ERRCODES = if NUM_ERRCODES == 0 {
                erts_alloc(ErtsAlcType::DDLL_ERRCODES, bytes)
                    .cast()
                    .as_ptr()
            } else {
                erts_realloc(
                    ErtsAlcType::DDLL_ERRCODES,
                    NonNull::new_unchecked(ERRCODES.cast()),
                    bytes,
                )
                .cast()
                .as_ptr()
            };
        }
        let index = NUM_ERRCODES;
        ERRCODES
            .add(index as usize)
            .write(my_strdup_in(ErtsAlcType::DDLL_ERRCODES, text));
        NUM_ERRCODES += 1;
        index
    }
}

/// `errcodes[index]`, or `None` past `num_errcodes`.
///
/// # Safety
/// The caller holds the driver list write lock.
// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_error), OTP-29.1.1.
pub unsafe fn errcode(index: usize) -> Option<&'static CStr> {
    // SAFETY: The lock or the legacy caller's serialization excludes writers. Once
    // inserted, the text is never freed, and resizing only moves the array of pointers.
    unsafe { (index < NUM_ERRCODES as usize).then(|| CStr::from_ptr(ERRCODES.add(index).read())) }
}
