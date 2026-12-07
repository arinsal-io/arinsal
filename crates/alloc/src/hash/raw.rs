#![allow(unsafe_code)]

//! Port of erts/emulator/beam/hash.c (the bucket array and chain links as raw memory),
//! OTP-29.1.1.

use super::{HashBucket, HashValue};
use crate::typed::{AllocBlock, ErtsAlcType};

/// The chain head at `ix` of the bucket array at `bucket`.
#[inline(always)]
pub(super) fn head(bucket: usize, ix: usize) -> usize {
    // SAFETY: `bucket` is a live array of at least `ix + 1` words, replaced only by `rehash`
    // under the write lock, and this is reached only through a guard of that lock.
    unsafe { (bucket as *const usize).add(ix).read() }
}

/// Link `addr` as the chain head at `ix`; the caller holds the write lock.
pub(super) fn set_head(bucket: usize, ix: usize, addr: usize) {
    // SAFETY: as `head`; the caller is the write guard.
    unsafe { (bucket as *mut usize).add(ix).write(addr) }
}

/// `erts_free` of a block `alloc_zeroed` returned.
pub fn free_words(ty: ErtsAlcType, addr: usize, words: usize) {
    let ptr = std::ptr::NonNull::new(addr as *mut u8).expect("live block address");
    // SAFETY: `addr` and `words` describe a block `alloc_zeroed` made with type `ty` and nothing
    // else owns or reads it: the caller holds the write lock that guards every reader of bucket
    // arrays.
    drop(unsafe { AllocBlock::from_raw(ptr, ty, words) });
}

/// The entry at `addr`, whose first field is its `HashBucket`.
#[inline(always)]
pub fn entry_ref<'a, E>(addr: usize) -> &'a E {
    // SAFETY: every nonzero address that the table stores is an entry made by
    // `HashFunctions::alloc` and initialised before `hash_put` links it, and the `repr(C)` entry
    // begins with its `HashBucket`. Entries are released only by `hash_erase` under the write
    // lock (never for the atom table, whose readers are lock-free), so a guard of the table lock
    // keeps every linked entry live.
    unsafe { &*(addr as *const E) }
}

// Port of hash.h:133-145 (hash_fetch), OTP-29.1.1.
#[inline(always)]
pub(super) fn matches_hash(bucket: &HashBucket, hash: HashValue) -> bool {
    // SAFETY: hash_fetch holds a shared borrow of the table. The stored hash is set before
    // its entry is linked and cannot change while the hash table is readable.
    unsafe { bucket.hvalue.as_ptr().read() == hash }
}
