//! `static struct erl_drv_entry` of the linked-in drivers.
// Port of erts/emulator/beam/erl_driver.h (struct erl_drv_entry), OTP-29.1.1.

use super::ErlDrvEntry;

// SAFETY: an entry is read-only after it is built; its pointers name static strings and the
// driver's own functions, as a C `static struct erl_drv_entry` does.
unsafe impl Sync for ErlDrvEntry {}
