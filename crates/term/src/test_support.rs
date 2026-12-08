//! Test link symbols for term binaries without the VM: erl_hl_timer.c and erl_node_tables.c.

use std::ffi::c_void;
use std::sync::Mutex;

static TEST_DIST_ENTRY: u8 = 0;

arinsal_erts_process::vm_less_scheduler_symbols!();

/// Stand-in for the scheduler timer service of erl_hl_timer.c: callback timers wait on a manual
/// clock that only [`erts_test_advance_timers`] moves, so tests of delayed work (node table
/// delayed delete) never depend on wall-clock scheduling.
struct TimerService {
    now_ms: u64,
    timers: Vec<CallbackTimer>,
}

/// One pending `erts_start_timer_callback`.
struct CallbackTimer {
    deadline_ms: u64,
    callback: fn(usize),
    arg: usize,
}

static TIMER_SERVICE: Mutex<TimerService> = Mutex::new(TimerService {
    now_ms: 0,
    timers: Vec::new(),
});

fn timer_service() -> std::sync::MutexGuard<'static, TimerService> {
    TIMER_SERVICE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[unsafe(no_mangle)]
pub extern "Rust" fn erts_start_timer_callback(timeout_ms: u64, callback: fn(usize), arg: usize) {
    let mut service = timer_service();
    let deadline = service.now_ms + timeout_ms;
    service.timers.push(CallbackTimer {
        deadline_ms: deadline,
        callback,
        arg,
    });
}

/// Move the manual clock forward and run, in deadline order, every callback that became due.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_test_advance_timers(elapsed_ms: u64) {
    let target = timer_service().now_ms + elapsed_ms;
    loop {
        let due = {
            let mut service = timer_service();
            let next = service
                .timers
                .iter()
                .enumerate()
                .filter(|(_, timer)| timer.deadline_ms <= target)
                .min_by_key(|(_, timer)| timer.deadline_ms)
                .map(|(index, _)| index);
            let Some(index) = next else {
                service.now_ms = target;
                return;
            };
            let timer = service.timers.remove(index);
            service.now_ms = service.now_ms.max(timer.deadline_ms);
            timer
        };
        (due.callback)(due.arg);
    }
}

#[unsafe(no_mangle)]
pub extern "Rust" fn erts_find_or_insert_dist_entry(_sysname: u64) -> *mut c_void {
    std::ptr::addr_of!(TEST_DIST_ENTRY).cast_mut().cast()
}

#[unsafe(no_mangle)]
pub extern "Rust" fn erts_deref_dist_entry(_dep: *mut c_void) {}

#[unsafe(no_mangle)]
pub extern "Rust" fn erts_ref_dist_entry(_dep: *mut c_void) {}
