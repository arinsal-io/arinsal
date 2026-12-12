//! Driver-list lock and monitor reference storage shared by the driver and NIF APIs.
// Port of erts/emulator/beam/io.c, OTP-29.1.1.

use std::mem::MaybeUninit;

mod raw;
pub use raw::{
    driver_compare_monitors, erts_driver_list_lock, erts_driver_monitor_to_ref,
    erts_ref_to_driver_monitor, init_driver_list_lock,
};

/// Driver-list write guard. The legacy driver ABI can carry a lock held by its caller.
pub type DriverListWriteGuard = Option<arinsal_alloc::ethread::EthrRwMutexWriteGuard<'static>>;

/// C driver storage for the bytes of an ordinary reference thing.
// Port of erts/emulator/beam/erl_drv_nif.h (ErlDrvMonitor), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ErlDrvMonitor {
    data: [MaybeUninit<u8>; 4 * size_of::<usize>()],
}

impl ErlDrvMonitor {
    /// Storage for the output of a monitor call or for a fired monitor.
    pub const fn uninit() -> Self {
        Self {
            data: [MaybeUninit::uninit(); 4 * size_of::<usize>()],
        }
    }
}
