#[cfg(target_os = "linux")]
pub(crate) mod sys_time;
#[cfg(not(target_os = "linux"))]
pub(crate) mod sys_time_fallback;
pub use crate::proc_ref::raw::with_task_main_lock;
mod ets;
