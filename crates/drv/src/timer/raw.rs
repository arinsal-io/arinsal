// Port of erts/emulator/beam/erl_port_task.c (port_timeout_proc), OTP-29.1.1.

use crate::DriverPort;

/// `port_timeout_common(port, tmr)`: the scheduler timer `tmr` fired. `true` when it was
/// still the port's timer, so the timeout took the word and its reference.
// Port of erts/emulator/beam/erl_hl_timer.c (port_timeout_common), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_port_timeout_proc(port: *mut (), epoch: u64, _tmr: u64) -> bool {
    // SAFETY: the scheduler timer retains the owning port reference until this callback returns;
    // `PortTimerRequest` stores the address of its embedded `DriverPort` header.
    let port = unsafe { &*port.cast::<DriverPort>() };
    // The armed epoch names the same timer as the word: `set_timer` stores both together.
    port.timer_expired(epoch)
}
