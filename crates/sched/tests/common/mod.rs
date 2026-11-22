use arinsal_sched::{Scheduler, Task};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

static PORT_TIMEOUT: Mutex<Option<(usize, u64)>> = Mutex::new(None);

pub fn reset_port_timeout() {
    *PORT_TIMEOUT.lock().unwrap() = None;
}

pub fn take_port_timeout() -> Option<(usize, u64)> {
    PORT_TIMEOUT.lock().unwrap().take()
}

#[unsafe(no_mangle)]
pub extern "Rust" fn erts_port_timeout_proc(port: *mut (), epoch: u64, _tmr: u64) -> bool {
    *PORT_TIMEOUT.lock().unwrap() = Some((port.addr(), epoch));
    // The test port never cancels its timer: the timeout always wins `prt->common.timer`.
    true
}

/// Runs `f` on normal scheduler `sched_id` from its misc aux work: erts creates a timer only on
/// the calling scheduler's wheel (setup_bif_timer, erl_hl_timer.c).
pub fn on_scheduler<T: Task, R: Send + 'static>(
    scheduler: &Arc<Scheduler<T>>,
    sched_id: usize,
    f: impl FnOnce(&Scheduler<T>) -> R + Send + 'static,
) -> R {
    let (reply, answer) = mpsc::channel();
    let shared = Arc::clone(scheduler);
    scheduler.erts_schedule_misc_aux_work(sched_id, move || {
        let result = f(&shared);
        // The test thread keeps the last reference: dropping it joins the schedulers.
        drop(shared);
        let _ = reply.send(result);
    });
    answer.recv_timeout(Duration::from_secs(60)).unwrap()
}
