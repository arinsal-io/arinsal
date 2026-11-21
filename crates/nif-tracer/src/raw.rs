//! Raw NIF ABI arguments and `priv_data` pointers.
// Port of the C ABI boundary of erts/emulator/nifs/common/erl_tracer_nif.c, OTP-29.1.1.

use std::ffi::{c_int, c_void};

use arinsal_term::Term;

/// The arguments supplied to one NIF entry point.
pub(crate) fn args<'a>(argc: c_int, argv: *const Term) -> &'a [Term] {
    let Ok(len) = usize::try_from(argc) else {
        return &[];
    };
    if argv.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: the emulator passes `argc` live argument registers at `argv` for the NIF call.
    unsafe { std::slice::from_raw_parts(argv, len) }
}

/// `*priv_data = value` in a load callback.
pub(crate) fn put_priv(priv_data: *mut *mut c_void, value: *mut c_void) {
    if !priv_data.is_null() {
        // SAFETY: the emulator passes a writable `void **priv_data` to the callback.
        unsafe { priv_data.write(value) }
    }
}

/// Read `*priv_data` in an upgrade callback.
pub(crate) fn get_priv(priv_data: *mut *mut c_void) -> *mut c_void {
    if priv_data.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: the emulator passes a readable `void **priv_data` to the callback.
    unsafe { priv_data.read() }
}
