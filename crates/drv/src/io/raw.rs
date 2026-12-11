//! Port of erts/emulator/beam/io.c (monitor reference copies and comparison), OTP-29.1.1.

use super::ErlDrvMonitor;
use arinsal_term::{Term, raw::ERTS_REF_THING_SIZE};
use std::ffi::c_int;
use std::mem::MaybeUninit;
use std::ptr;

const REF_THING_BYTES: usize = ERTS_REF_THING_SIZE * size_of::<Term>();
const _: () = assert!(REF_THING_BYTES <= size_of::<ErlDrvMonitor>());

/// Copy the live ordinary reference thing into the C buffer, preserving the unused bytes.
// Port of erts/emulator/beam/io.c (erts_ref_to_driver_monitor), OTP-29.1.1.
pub fn erts_ref_to_driver_monitor(reference: Term, monitor: &mut ErlDrvMonitor) {
    // SAFETY: the caller holds the live ordinary reference, and the destination has room
    // for all its bytes even if the driver or NIF has not initialized the buffer yet.
    unsafe {
        ptr::copy_nonoverlapping(
            reference.raw_ptr().cast::<u8>(),
            monitor.data.as_mut_ptr().cast::<u8>(),
            REF_THING_BYTES,
        );
    }
}

/// Copy a monitor produced by a successful monitor call or callback into aligned storage.
/// The returned reference uses that storage for its lifetime.
// Port of erts/emulator/beam/io.c (erts_driver_monitor_to_ref), OTP-29.1.1.
pub fn erts_driver_monitor_to_ref(
    buffer: &mut [MaybeUninit<u64>; ERTS_REF_THING_SIZE],
    monitor: &ErlDrvMonitor,
) -> Term {
    let words = buffer.as_mut_ptr();
    // SAFETY: the monitor's ordinary reference fills the aligned buffer, which the caller
    // keeps live while it uses the resulting term.
    unsafe {
        ptr::copy_nonoverlapping(
            monitor.data.as_ptr().cast::<u8>(),
            words.cast::<u8>(),
            REF_THING_BYTES,
        );
        Term::from_raw_bits(words.expose_provenance() as u64 | 2)
    }
}

/// Compare just the bytes initialized by `erts_ref_to_driver_monitor`.
// Port of erts/emulator/beam/io.c (driver_compare_monitors), OTP-29.1.1.
pub fn driver_compare_monitors(first: &ErlDrvMonitor, second: &ErlDrvMonitor) -> c_int {
    // SAFETY: both monitors came from successful monitor calls or callbacks, which initialize
    // the reference bytes. The two buffers may alias.
    unsafe {
        libc::memcmp(
            ptr::from_ref(first).cast(),
            ptr::from_ref(second).cast(),
            REF_THING_BYTES,
        )
    }
}
