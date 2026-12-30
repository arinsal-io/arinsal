//! Raw static storage for `unique_data`.
//!
//! Port of erts/emulator/beam/erl_bif_unique.c (`unique_data`, `init_unique_integer`), OTP-29.1.1.

use arinsal_thr_progress::{ErtsCacheAligned, erts_cache_aligned};
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU64, Ordering};

/// `unique_data.r.o`, written once in `init_unique_scheduler_count`
/// before scheduler threads start and read directly without atomics or branches afterwards.
// Port of erts/emulator/beam/erl_bif_unique.c:442-456 (`unique_data`), OTP-29.1.1.
pub(super) struct UniqueDataRead {
    pub(super) left_shift: u32,
    pub(super) right_shift: u32,
    pub(super) mask: u64,
}

/// `r.o` and `w`, each on lines of its own.
struct UniqueData {
    r: ErtsCacheAligned<UnsafeCell<UniqueDataRead>>,
    w: ErtsCacheAligned<UniqueDataWrite>,
}

struct UniqueDataWrite {
    val1: AtomicU64,
}

// SAFETY: `r` is initialized at compile time and written once during single-threaded VM startup
// (`init_unique_scheduler_count`) before scheduler threads are spawned; all subsequent accesses
// are read-only. `w.val1` is an `AtomicU64`.
unsafe impl Sync for UniqueData {}

erts_cache_aligned! {
    static UNIQUE_DATA: UniqueData = UniqueData {
        r: ErtsCacheAligned::new(UnsafeCell::new(layout_for(5))),
        w: ErtsCacheAligned::new(UniqueDataWrite {
            val1: AtomicU64::new(u64::MAX),
        }),
    };
}

pub(super) const fn layout_for(bits: u32) -> UniqueDataRead {
    UniqueDataRead {
        left_shift: bits,
        right_shift: 64 - bits,
        mask: (1_u64 << bits) - 1,
    }
}

/// Write `unique_data.r.o` and initialize `unique_data.w.val1` once at startup before scheduler
/// threads are spawned.
// Port of erts/emulator/beam/erl_bif_unique.c (`init_unique_integer`), OTP-29.1.1.
pub(super) fn init_unique_data(bits: u32) {
    // SAFETY: Called once at VM startup before scheduler threads are spawned; no concurrent
    // readers exist during initialization.
    unsafe {
        *UNIQUE_DATA.r.get() = layout_for(bits);
    }
    UNIQUE_DATA.w.val1.store(u64::MAX, Ordering::Relaxed);
}

#[inline(always)]
pub(super) fn unique_data_read() -> &'static UniqueDataRead {
    // SAFETY: `UNIQUE_DATA.r` is statically initialized and only written once in
    // `init_unique_data` before scheduler threads start.
    unsafe { &*UNIQUE_DATA.r.get() }
}

#[inline]
pub(super) fn next_global_val1() -> u64 {
    UNIQUE_DATA
        .w
        .val1
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_add(1)
}
