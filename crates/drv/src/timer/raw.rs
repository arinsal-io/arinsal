// Port of erts/emulator/beam/erl_port_task.c (port_timeout_proc), OTP-29.1.1.

use crate::DriverPort;

/// Schedule a port's timeout task after its scheduler timer fires.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_port_timeout_proc(port: *mut (), epoch: u64) {
    // SAFETY: the scheduler timer retains the owning port reference until this callback returns;
    // `PortTimerRequest` stores the address of its embedded `DriverPort` header.
    let port = unsafe { &*port.cast::<DriverPort>() };
    port.timer_expired(epoch);
}
