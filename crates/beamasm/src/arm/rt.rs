//! Runtime ABI names used by the AArch64 emitter modules.

pub use crate::raw::*;

// Process-main symbols re-exported from the raw C ABI declarations: `erts_schedule`,
// `copy_in_registers`, `copy_out_registers`, `erts_psd_get`,
// `check_monitor_long_schedule`, `erts_timestamp_millis`, and `the_active_code_index`.
// Port of erts/emulator/beam/jit/arm/process_main.cpp (schedule_next), OTP-29.1.1.

/// `Uint erts_system_monitor_long_schedule` (erl_process.h): read by the generated
/// `schedule_next` through its address.
pub use arinsal_erts_process::erts_system_monitor_long_schedule;
