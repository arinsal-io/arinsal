//! Raw scheduler state, port of erts/emulator/beam/erl_process.c, OTP-29.1.1.

pub mod sched_data_key;
#[cfg(target_os = "linux")]
pub mod sys_time;
#[cfg(not(target_os = "linux"))]
pub mod sys_time_fallback;
pub mod timer_wheel;
