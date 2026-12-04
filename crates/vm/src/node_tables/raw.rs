//! Raw `DistEntry *` operations from erl_node_tables.c.

use super::{DistEntry, DistEntryRef, find_or_insert_dist_entry_atom};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use arinsal_term::Term;
use std::ffi::c_void;
use std::mem::size_of;
use std::num::NonZeroUsize;
use std::sync::atomic::Ordering;

/// Build the debug view of the global `monitor_nodes` subscription list.
// Port of erts/emulator/beam/dist.c (erts_processes_monitoring_nodes, nodes_monitor_info), OTP-29.1.1.
pub(crate) fn erts_processes_monitoring_nodes(
    process: &mut crate::Process,
) -> Result<Term, crate::VmError> {
    use super::{NODES_MON_DOWN_REASON, NODES_MON_HIDDEN, NODES_MON_VISIBLE, NODES_MONITORS};
    let scheduler = process.runtime.scheduler()?;
    let mut result = Term::NIL;
    scheduler.with_thread_progress_blocked(|| {
        let monitors = NODES_MONITORS.lock().unwrap();
        let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
        let mut builder = arinsal_term::TermBuilder::new(&mut heap);
        for monitor in monitors.iter() {
            // SAFETY: thread progress is blocked and the subscription list mutex is held.
            let count = unsafe { crate::monitor_link::raw::blocked_nodes_monitor_count(monitor) };
            let opts = monitor
                .nodes_monitor_key()
                .as_small()
                .expect("node monitor options");
            let types = opts & (NODES_MON_VISIBLE | NODES_MON_HIDDEN);
            for _ in 0..count {
                let mut options = Term::NIL;
                if types != 0 {
                    let node_type = match types {
                        NODES_MON_VISIBLE => "visible",
                        NODES_MON_HIDDEN => "hidden",
                        _ => "all",
                    };
                    let entry = builder.tuple2(
                        crate::atom_cache::put("node_type"),
                        crate::atom_cache::put(node_type),
                    );
                    options = builder.cons(entry, options);
                }
                if opts & NODES_MON_DOWN_REASON != 0 {
                    options = builder.cons(crate::atom_cache::put("nodedown_reason"), options);
                }
                let entry = builder.tuple2(monitor.other(), options);
                result = builder.cons(entry, result);
            }
        }
    });
    Ok(result)
}

/// Borrow the entry for no longer than its counted reference.
pub(super) fn dist_entry_ref(dep: &DistEntryRef) -> &DistEntry {
    // SAFETY: a `DistEntryRef` owns one erts reference, so the table cannot remove this entry.
    unsafe { &*(dep.0 as *const DistEntry) }
}

/// Take the reference owned by a copied `ErtsDistExternal`.
// Port of erts/emulator/beam/external.c (erts_make_dist_ext_copy), OTP-29.1.1.
pub(crate) fn retain_dist_ext_entry(dep: &DistEntry) -> arinsal_term::dist_ext::DistEntryRef {
    let addr = NonZeroUsize::new(std::ptr::from_ref(dep) as usize).expect("live DistEntry pointer");
    // SAFETY: `dep` is live through the borrow while the descriptor takes its own reference.
    unsafe { arinsal_term::dist_ext::DistEntryRef::retain(addr) }
}

impl AsRef<DistEntry> for arinsal_term::dist_ext::DistEntryRef {
    fn as_ref(&self) -> &DistEntry {
        // SAFETY: the descriptor owns one erts reference, so the entry stays live.
        unsafe { &*(self.addr().get() as *const DistEntry) }
    }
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

/// `erts_deref_dist_entry`: release a reference owned by an `ErlNode` or external descriptor.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_deref_dist_entry(dep: *mut c_void) {
    drop(dist_entry_from_raw(dep.cast()));
}

/// `erts_ref_dist_entry`: retain a distribution entry.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_ref_dist_entry(dep: *mut c_void) {
    with_dist_entry(dep.cast(), |entry| {
        let refc = entry.refc.fetch_add(1, Ordering::AcqRel) + 1;
        debug_assert!(refc >= 2);
    });
}
