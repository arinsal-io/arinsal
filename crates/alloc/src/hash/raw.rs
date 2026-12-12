#![allow(unsafe_code)]

//! Port of erts/emulator/beam/hash.c (the bucket array and chain links as raw memory),
//! OTP-29.1.1.

use std::ffi::c_void;
use std::ptr::NonNull;

use super::{Hash, HashBucket, HashValue};
use crate::typed::{ErtsAlcType, erts_alloc, erts_free};

// SAFETY: a `Hash` owns its bucket vector (`HashBucket **bucket`), as the C struct does. Shared
// access only reads it (`hash_get`, `hash_foreach`); `rehash`, `hash_put` and `hash_erase` take
// `&mut Hash`, which the owner hands out under the table's write lock.
unsafe impl<F: Send> Send for Hash<F> {}
// SAFETY: as for `Send`: readers through `&Hash` never write the vector or a chain link.
unsafe impl<F: Sync> Sync for Hash<F> {}

/// The chain head `h->bucket[ix]`.
#[inline(always)]
pub(super) fn head(bucket: *mut *mut HashBucket, ix: usize) -> *mut HashBucket {
    // SAFETY: `bucket` is a live vector of at least `ix + 1` `HashBucket *`, replaced only by
    // `rehash` under the write lock, and this is reached only through a guard of that lock.
    unsafe { bucket.add(ix).read() }
}

/// Link `b` as the chain head at `ix`; the caller holds the write lock.
pub(super) fn set_head(bucket: *mut *mut HashBucket, ix: usize, b: *mut HashBucket) {
    // SAFETY: as `head`; the caller is the write guard, or `hash_init`/`rehash` zeroing a
    // vector `meta_alloc` just returned that nothing else references yet.
    unsafe { bucket.add(ix).write(b) }
}

/// `memzero(bucket, slots * sizeof(HashBucket *))` of a vector `meta_alloc` just returned.
// Port of hash.c (hash_init, rehash), OTP-29.1.1.
pub(super) fn memzero(bucket: *mut *mut HashBucket, slots: usize) {
    for ix in 0..slots {
        set_head(bucket, ix, std::ptr::null_mut());
    }
}

/// `HMALLOC_FUN` `erts_alloc`.
// Port of erts/emulator/beam/atom.c (init_atom_table: `f.meta_alloc = erts_alloc`), OTP-29.1.1.
pub(super) fn hash_erts_alloc(ty: ErtsAlcType, size: usize) -> *mut c_void {
    erts_alloc(ty, size).as_ptr().cast()
}

/// `HMFREE_FUN` `erts_free`.
// Port of erts/emulator/beam/atom.c (init_atom_table: `f.meta_free = erts_free`), OTP-29.1.1.
pub(super) fn hash_erts_free(ty: ErtsAlcType, ptr: *mut c_void) {
    erts_free(ty, NonNull::new(ptr.cast()).expect("a live bucket vector"));
}

// Port of erts/emulator/beam/erl_errno_str.c (errno_meta_alloc, alloc: `malloc` when
// `used_before_init`), OTP-29.1.1.
pub(super) fn alloc_buckets(_ty: ErtsAlcType, size: usize) -> *mut c_void {
    // SAFETY: malloc has no precondition; the result is checked below.
    let array = unsafe { libc::malloc(size) };
    assert!(!array.is_null(), "allocate errno hash buckets");
    array
}

// Port of erts/emulator/beam/erl_errno_str.c (errno_meta_free, dealloc: `free` when
// `used_before_init`), OTP-29.1.1.
pub(super) fn free_buckets(_ty: ErtsAlcType, ptr: *mut c_void) {
    // SAFETY: the hash owns the old bucket allocation from alloc_buckets.
    unsafe { libc::free(ptr) };
}

/// The entry whose first field is the linked bucket `b`.
#[inline(always)]
pub fn entry_ref<'a, E>(b: *const HashBucket) -> &'a E {
    // SAFETY: every non-null `HashBucket *` that the table stores is an entry made by
    // `HashFunctions::alloc` and initialised before `hash_put` links it, and the `repr(C)` entry
    // begins with its `HashBucket`. Entries are released only by `hash_erase` under the write
    // lock (never for the atom table, whose readers are lock-free), so a guard of the table lock
    // keeps every linked entry live.
    unsafe { &*b.cast::<E>() }
}

// Port of hash.h:133-145 (hash_fetch), OTP-29.1.1.
#[inline(always)]
pub(super) fn matches_hash(bucket: &HashBucket, hash: HashValue) -> bool {
    // SAFETY: hash_fetch holds a shared borrow of the table. The stored hash is set before
    // its entry is linked and cannot change while the hash table is readable.
    unsafe { bucket.hvalue.as_ptr().read() == hash }
}
