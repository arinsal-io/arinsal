//! The NIF ABI boundary of `prim_file`: the argument vector, the `efile` resource payload and
//! new binaries. Every raw access of the library is here; the NIF bodies are safe.
// Port of the C-ABI side of erts/emulator/nifs/common/prim_file_nif.c, OTP-29.1.1.

use std::ffi::{c_int, c_void};
use std::fs::File;
use std::io::IoSlice;
use std::sync::Mutex;

use arinsal_nif::{ErlNifEnv, ErlNifIOVec, SysIOVec, enif_inspect_iovec};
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

/// Keep the inline vector and the inspected argument live through a vectored write.
// Port of erts/emulator/nifs/common/prim_file_nif.c (write_nif_impl, pwrite_nif_impl),
// OTP-29.1.1.
pub(crate) fn with_iovec<R>(
    env: *mut ErlNifEnv,
    list: Term,
    write: impl FnOnce(&mut [IoSlice<'_>], Term) -> R,
) -> Option<R> {
    const {
        assert!(size_of::<SysIOVec>() == size_of::<IoSlice<'_>>());
        assert!(align_of::<SysIOVec>() == align_of::<IoSlice<'_>>());
    }
    let mut storage = ErlNifIOVec::prealloc();
    let mut input = &raw mut storage;
    let mut tail = Term::NIL;
    if enif_inspect_iovec(env, 64, list, &mut tail, &mut input) == 0 {
        return None;
    }
    // SAFETY: inspection succeeded, so `input` points to the exclusive writable inline or
    // environment table. IoSlice and SysIOVec both have the Unix iovec ABI. All entries
    // point to readable argument or environment-owned bytes until the callback returns.
    let iov = unsafe {
        std::slice::from_raw_parts_mut((*input).iov.cast::<IoSlice<'_>>(), (*input).iovcnt as usize)
    };
    Some(write(iov, tail))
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

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_nif::NifMessageEnv;
    use arinsal_term::{ProcessHeap, TermBuilder};
    use similar_asserts::assert_eq;

    #[test]
    fn write_iovec_references_aligned_refc_and_copies_other_bytes() {
        arinsal_vm::ensure_nif_exports();
        arinsal_difftest::start_test_allocators();
        let mut heap = ProcessHeap::with_words(1024);
        let mut builder = TermBuilder::new(&mut heap);
        let refc = builder.binary(&[0x5a; 128]).unwrap();
        let small = builder.binary(b"small").unwrap();
        let empty = builder.binary(b"").unwrap();
        let mut bytes = [0; 128];
        bytes[..3].copy_from_slice(&[0xaa, 0xcc, 0xf0]);
        let source = builder.binary(&bytes).unwrap();
        let unaligned = builder.sub_binary(source, 3, 16).unwrap();
        let mut list = Term::NIL;
        for item in [refc, unaligned, small, empty, refc] {
            list = builder.cons(item, list);
        }
        let base =
            arinsal_term::erl_bits::with_binary_bytes(refc, |view| view.bytes().as_ptr()).unwrap();
        let mut env = NifMessageEnv::new();
        with_iovec(env.env(), list, |iov, tail| {
            assert_eq!(tail, Term::NIL);
            assert_eq!(iov.len(), 4);
            assert_eq!(iov[0].as_ptr(), base);
            assert_eq!(iov[0].len(), 128);
            assert_eq!(&*iov[1], b"small");
            assert_eq!(&*iov[2], &[0x56, 0x67]);
            assert_eq!(iov[3].as_ptr(), base);
        })
        .unwrap();
    }
}
