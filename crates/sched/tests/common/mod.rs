use std::sync::Mutex;

static PORT_TIMEOUT: Mutex<Option<(usize, u64)>> = Mutex::new(None);

pub fn reset_port_timeout() {
    *PORT_TIMEOUT.lock().unwrap() = None;
}

pub fn take_port_timeout() -> Option<(usize, u64)> {
    PORT_TIMEOUT.lock().unwrap().take()
}

#[unsafe(no_mangle)]
pub extern "Rust" fn erts_port_timeout_proc(port: *mut (), epoch: u64) {
    *PORT_TIMEOUT.lock().unwrap() = Some((port.addr(), epoch));
}
