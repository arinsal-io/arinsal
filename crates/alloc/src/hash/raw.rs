#![allow(unsafe_code)]

//! Port of erts/emulator/beam/hash.c (the bucket array and chain links as raw memory),
//! OTP-29.1.1.

use super::{HashBucket, HashValue};
use crate::typed::{AllocBlock, ErtsAlcType};

/// The chain head `h->bucket[ix]` of the bucket array at `bucket`.
#[inline(always)]
pub(super) fn head(bucket: usize, ix: usize) -> *mut HashBucket {
    // SAFETY: `bucket` is a live array of at least `ix + 1` `HashBucket *`, replaced only by
    // `rehash` under the write lock, and this is reached only through a guard of that lock.
    unsafe { (bucket as *const *mut HashBucket).add(ix).read() }
}

/// Link `b` as the chain head at `ix`; the caller holds the write lock.
pub(super) fn set_head(bucket: usize, ix: usize, b: *mut HashBucket) {
    // SAFETY: as `head`; the caller is the write guard.
    unsafe { (bucket as *mut *mut HashBucket).add(ix).write(b) }
}

/// `erts_free` of a block `alloc_zeroed` returned.
pub fn free_words(ty: ErtsAlcType, addr: usize, words: usize) {
    let ptr = std::ptr::NonNull::new(addr as *mut u8).expect("live block address");
    // SAFETY: `addr` and `words` describe a block `alloc_zeroed` made with type `ty` and nothing
    // else owns or reads it: the caller holds the write lock that guards every reader of bucket
    // arrays.
    drop(unsafe { AllocBlock::from_raw(ptr, ty, words) });
}

// Port of erts/emulator/beam/erl_errno_str.c (errno_meta_alloc), OTP-29.1.1.
pub(super) fn alloc_buckets(_ty: ErtsAlcType, words: usize) -> usize {
    // SAFETY: calloc initializes a suitably aligned array of `words` bucket heads.
    let array = unsafe { libc::calloc(words, size_of::<usize>()) };
    assert!(!array.is_null(), "allocate errno hash buckets");
    array as usize
}

// Port of erts/emulator/beam/erl_errno_str.c (errno_meta_free), OTP-29.1.1.
pub(super) fn free_buckets(_ty: ErtsAlcType, addr: usize, _words: usize) {
    // SAFETY: the hash owns the old bucket allocation from alloc_buckets.
    unsafe { libc::free(addr as *mut libc::c_void) };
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
