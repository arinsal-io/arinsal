//! The word reads and destructive writes of `erts_deep_process_dump`: heap, stack, literal
//! area and Binary words named by address. Every `unsafe` of the deep process dump lives here.
//!
//! Every caller runs inside `erl_crash_dump_v` after `erts_thr_progress_fatal_error_wait`:
//! every managed thread is blocked for good, so the dumping thread owns all process heaps,
//! literal areas and Binaries, and the addresses it passes come from live terms, stack slots,
//! the code headers or the persistent-term table. erts writes over these words the same way
//! (heap_dump marks visited objects in place) since the node exits right after the dump.
// Port of erts/emulator/beam/erl_process_dump.c (heap_dump, dump_bin_ref, dump_binaries,
// dump_module_literals, init_literal_areas, mark_literal), OTP-29.1.1.

use arinsal_term::Term;
use std::sync::atomic::{AtomicU64, Ordering};

/// The word at `addr`.
#[inline]
pub(super) fn word(addr: usize) -> u64 {
    // SAFETY: see the module comment; `addr` is a word of a live heap object, stack slot,
    // literal area or Binary header, or the caller's own sentinel word.
    unsafe { (addr as *const u64).read() }
}

/// Overwrite the word at `addr`.
#[inline]
pub(super) fn set_word(addr: usize, value: u64) {
    // SAFETY: see the module comment; the dump owns every word it overwrites.
    unsafe { (addr as *mut u64).write(value) }
}

/// The `len` bytes at `addr` (`orig_bytes`, heap bitstring data, external data).
pub(super) fn bytes<'a>(addr: usize, len: usize) -> &'a [u8] {
    if len == 0 {
        return &[];
    }
    // SAFETY: see the module comment; `addr..addr + len` is the payload of a live Binary or
    // bitstring that stays allocated until the node exits.
    unsafe { std::slice::from_raw_parts(addr as *const u8, len) }
}

/// The term of the tagged word `w` read from a live heap, stack or literal area.
#[inline]
pub(super) fn term(w: u64) -> Term {
    // SAFETY: `w` is a word the dump read from a live term location.
    unsafe { Term::from_raw_bits(w) }
}

/// `erts_atomic_xchg_nob(&binary->intern.refc, 0)` of the Binary at `binary`.
pub(super) fn binary_refc_xchg_zero(binary: usize) -> i64 {
    // SAFETY: `refc` is word 2 of every Binary (`struct binary_internals`), an atomic word.
    let refc = unsafe { &*((binary as *const u64).add(2).cast::<AtomicU64>()) };
    refc.swap(0, Ordering::Relaxed) as i64
}

/// The address of the caller's sentinel word `last`, which `heap_dump` reaches through
/// `next` like any heap word.
#[inline]
pub(super) fn addr_of(last: &mut u64) -> usize {
    std::ptr::from_mut(last).addr()
}
