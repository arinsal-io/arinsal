//! erts services below the process and port core that crates under `arinsal_vm` use: the
//! driver thread interface (erl_drv_thread.c), the misc aux work queue (erl_process.c), `ErtsThrQ` (erl_thr_queue.c) and the
//! `erl_errno_id` names (erl_errno_str.c). The port, driver ABI and port-task code live in
//! `arinsal_vm::drv` next to the process struct and run queues they call into.
// Port of erts/emulator/beam/erl_errno_str.c, erl_thr_queue.c, OTP-29.1.1.
// The erts functions the unit-tested code reaches are the VM's.
#[cfg(test)]
use arinsal_vm as _;

pub mod erl_drv_thread;
pub mod erl_io_queue;
pub mod misc_aux_work;
pub mod thr_queue;

use arinsal_erts_process::ssi;
use arinsal_thr_progress as thr_progress;
use std::borrow::Cow;

mod errno_table {
    include!(concat!(env!("OUT_DIR"), "/errno.rs"));
}

/// `erl_errno_id` names for this platform (erts/emulator/beam/erl_errno_str.c:1229).
pub fn errno_id(eno: i32) -> String {
    errno_name(eno).into_owned()
}

/// Borrow the platform name returned by `erl_errno_id` for known errors.
// Port of erts/emulator/beam/erl_errno_str.c (erl_errno_id), OTP-29.1.1.
pub fn errno_name(eno: i32) -> Cow<'static, str> {
    errno_table::ERRNO_NAMES
        .iter()
        .find(|(code, _)| *code == eno)
        .map_or_else(
            || Cow::Owned(format!("errno_{eno}")),
            |&(_, name)| Cow::Borrowed(name),
        )
}
