//! Test link symbols for term binaries without the VM: erl_hl_timer.c and erl_node_tables.c.

use std::ffi::c_void;

static TEST_DIST_ENTRY: u8 = 0;

#[unsafe(no_mangle)]
pub extern "Rust" fn erts_start_timer_callback(timeout_ms: u64, callback: fn(usize), arg: usize) {
    std::thread::spawn(move || {
        if timeout_ms != 0 {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms));
        }
        callback(arg)
    });
}

#[unsafe(no_mangle)]
pub extern "Rust" fn erts_find_or_insert_dist_entry(_sysname: u64) -> *mut c_void {
    std::ptr::addr_of!(TEST_DIST_ENTRY).cast_mut().cast()
}

#[unsafe(no_mangle)]
pub extern "Rust" fn erts_deref_dist_entry(_dep: *mut c_void) {}

#[unsafe(no_mangle)]
pub extern "Rust" fn erts_ref_dist_entry(_dep: *mut c_void) {}
