//! The NIF ABI boundary of `prim_file`: the argument vector, the `efile` resource payload and
//! new binaries. Every raw access of the library is here; the NIF bodies are safe.
// Port of the C-ABI side of erts/emulator/nifs/common/prim_file_nif.c, OTP-29.1.1.

use std::ffi::{c_int, c_void};
use std::fs::File;
use std::sync::Mutex;

use arinsal_nif::ErlNifEnv;
use arinsal_term::Term;

/// `efile_data_t`: the payload of an `efile` resource.
// Port of erts/emulator/nifs/common/prim_file_nif.h (efile_data_t), OTP-29.1.1: the state
// lives in the resource; a closed file is `None` (EFILE_STATE_CLOSED).
pub(crate) struct EfileData {
    pub(crate) file: Mutex<Option<File>>,
}

/// `argv[0..argc]` of a NIF call.
pub(crate) fn args<'a>(argc: c_int, argv: *const Term) -> &'a [Term] {
    let Ok(len) = usize::try_from(argc) else {
        return &[];
    };
    if argv.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: the emulator passes `argc` live argument registers at `argv` for the call.
    unsafe { std::slice::from_raw_parts(argv, len) }
}

/// A new `efile` resource owning `file`, as a term of `env`.
// Port of erts/emulator/nifs/common/prim_file_nif.c:497-540 (open_nif: enif_alloc_resource,
// enif_make_resource, enif_release_resource), OTP-29.1.1.
pub(crate) fn new_efile(env: *mut ErlNifEnv, kind: *mut c_void, file: File) -> Option<Term> {
    let data = arinsal_nif::enif_alloc_resource(kind, size_of::<EfileData>()).cast::<EfileData>();
    if data.is_null() || !data.is_aligned() {
        return None;
    }
    // SAFETY: the resource has `size_of::<EfileData>()` aligned, unused bytes at `data`.
    unsafe {
        data.write(EfileData {
            file: Mutex::new(Some(file)),
        })
    };
    let term = arinsal_nif::enif_make_resource(env, data.cast());
    arinsal_nif::enif_release_resource(data.cast());
    Some(term)
}

/// The `efile` payload of `term`, when it is a resource of type `kind`.
// Port of erts/emulator/nifs/common/prim_file_nif.c:322-325 (file_handle_wrapper:
// enif_get_resource), OTP-29.1.1.
pub(crate) fn efile<'a>(kind: *mut c_void, term: Term) -> Option<&'a EfileData> {
    let mut data = std::ptr::null_mut();
    if arinsal_nif::enif_get_resource(std::ptr::null_mut(), term, kind, &mut data) == 0 {
        return None;
    }
    // SAFETY: a resource of the `efile` type holds an `EfileData` written by `new_efile`; the
    // term keeps it alive through the NIF call.
    unsafe { data.cast::<EfileData>().as_ref() }
}

/// The destructor of the `efile` type: the payload is dropped, closing a file still open.
pub(crate) extern "C" fn efile_dtor(_env: *mut ErlNifEnv, obj: *mut c_void) {
    // SAFETY: the resource is being freed and holds the `EfileData` written by `new_efile`.
    unsafe { obj.cast::<EfileData>().drop_in_place() }
}

/// A new binary of `env` holding `bytes`.
pub(crate) fn make_binary(env: *mut ErlNifEnv, bytes: &[u8]) -> Option<Term> {
    let mut term = Term::NIL;
    let data = arinsal_nif::enif_make_new_binary(env, bytes.len(), &mut term);
    if data.is_null() {
        return None;
    }
    // SAFETY: enif_make_new_binary returned `bytes.len()` writable bytes at `data`.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len()) };
    Some(term)
}

/// `*priv_data = value` in a load or upgrade callback.
pub(crate) fn put_priv(priv_data: *mut *mut c_void, value: *mut c_void) {
    if !priv_data.is_null() {
        // SAFETY: the emulator passes a writable `void **priv_data` to the callback.
        unsafe { priv_data.write(value) }
    }
}

/// `*priv_data` in an upgrade callback.
pub(crate) fn get_priv(priv_data: *mut *mut c_void) -> *mut c_void {
    if priv_data.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: the emulator passes a readable `void **priv_data` to the callback.
    unsafe { priv_data.read() }
}
