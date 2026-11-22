//! Raw `DistEntry *` operations from erl_node_tables.c.

use super::{DistEntry, DistEntryRef, find_or_insert_dist_entry_atom};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use arinsal_term::Term;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::Ordering;

/// Borrow the entry for no longer than its counted reference.
pub(super) fn dist_entry_ref(dep: &DistEntryRef) -> &DistEntry {
    // SAFETY: a `DistEntryRef` owns one erts reference, so the table cannot remove this entry.
    unsafe { &*(dep.0 as *const DistEntry) }
}

/// Access an entry while the caller's table lock or timer callback keeps its allocation live.
pub(super) fn with_dist_entry<R>(
    dep: *mut DistEntry,
    f: impl for<'a> FnOnce(&'a DistEntry) -> R,
) -> R {
    // SAFETY: table lookups call this while holding `DIST_TABLE`; the delete callback calls it
    // before it can remove the entry, while the hash table still owns the allocation.
    f(unsafe { &*dep })
}

/// Allocate one `ERTS_ALC_T_DIST_ENTRY` payload for the dist table hash.
pub(super) fn alloc_dist_entry(entry: DistEntry) -> *mut DistEntry {
    let words = size_of::<DistEntry>().div_ceil(size_of::<u64>());
    let block = AllocBlock::new(ErtsAlcType::DIST_ENTRY, words)
        .expect("erts_alloc: out of memory for DistEntry");
    let ptr = block.into_raw().cast::<DistEntry>();
    // SAFETY: the fresh typed allocation is aligned and large enough for one DistEntry.
    unsafe { ptr.as_ptr().write(entry) };
    ptr.as_ptr()
}

/// Free the entry payload after `hash_erase` unlinks it from `dist_table`.
pub(super) fn free_dist_entry(ptr: *mut DistEntry) {
    let words = size_of::<DistEntry>().div_ceil(size_of::<u64>());
    let allocation = std::ptr::NonNull::new(ptr.cast::<u8>()).expect("live DistEntry pointer");
    // SAFETY: hash_erase holds the dist table write lock and verified refc == -1, so no counted
    // reader can access this entry after it is unlinked.
    unsafe { std::ptr::drop_in_place(ptr) };
    // SAFETY: this pointer and size are the live `DIST_ENTRY` block returned by alloc_dist_entry.
    unsafe {
        drop(AllocBlock::from_raw(
            allocation,
            ErtsAlcType::DIST_ENTRY,
            words,
        ))
    };
}

pub(crate) fn dist_entry_into_raw(dep: DistEntryRef) -> *mut DistEntry {
    let dep = std::mem::ManuallyDrop::new(dep);
    dep.0 as *mut DistEntry
}

pub(crate) fn dist_entry_from_raw(dep: *mut DistEntry) -> DistEntryRef {
    DistEntryRef(dep as usize)
}

/// Clone the entry reference held by `erts_this_node`.
pub(crate) fn dist_entry_ref_from_addr(addr: usize) -> Option<DistEntryRef> {
    if addr == 0 {
        return None;
    }
    let dep = addr as *mut DistEntry;
    with_dist_entry(dep, |entry| {
        let refc = entry.refc.fetch_add(1, Ordering::AcqRel) + 1;
        debug_assert!(refc >= 2);
    });
    Some(DistEntryRef(addr))
}

/// `erts_find_or_insert_dist_entry(sysname)`: one owned `DistEntry` reference.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_find_or_insert_dist_entry(sysname: u64) -> *mut c_void {
    // SAFETY: the term crate supplies the tagged atom word from `ErlNode.sysname`.
    let sysname = unsafe { Term::from_raw_bits(sysname) }
        .as_atom()
        .expect("ErlNode sysname is an atom");
    let dep = find_or_insert_dist_entry_atom(sysname);
    dist_entry_into_raw(dep).cast()
}

/// `erts_deref_dist_entry`: release a reference owned by an `ErlNode`.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_deref_dist_entry(dep: *mut c_void) {
    drop(dist_entry_from_raw(dep.cast()));
}

/// `erts_ref_dist_entry`: take the additional `erts_this_dist_entry` reference.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_ref_dist_entry(dep: *mut c_void) {
    with_dist_entry(dep.cast(), |entry| {
        let refc = entry.refc.fetch_add(1, Ordering::AcqRel) + 1;
        debug_assert!(refc >= 2);
    });
}
