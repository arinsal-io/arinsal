//! Process inspection and status helpers ported from erl_process.c and erl_ptab.c.

use super::*;

/// Read a suspended process while holding its main process lock.
/// Port of erts/emulator/beam/erl_debugger.c:570-600, OTP-29.1.1.
pub(crate) fn inspect_suspended<R>(pid: Pid, inspect: impl FnOnce(&Process) -> R) -> Option<R> {
    if crate::suspend::suspend_total_of(pid) == 0 {
        return None;
    }
    let scheduler = crate::erl_process::erts_scheduler_if_started()?;
    scheduler.inspect_waiting(pid, |target| {
        if crate::suspend::suspend_total_of(pid) == 0 {
            return None;
        }
        Some(inspect(target))
    })?
}

/// Live pids in the node's process table.
///
/// Port of erts/emulator/beam/erl_ptab.c:1515 (`erts_ptab_processes_next`), OTP-29.1.1.
/// The process table is the set; spawn and exit do not maintain a second one.
pub(crate) fn process_pids() -> Vec<Pid> {
    let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() else {
        return Vec::new();
    };
    let max = arinsal_term::ptab::process_table_layout().max();
    let mut pids = Vec::new();
    let mut index = 0u32;
    loop {
        let (batch, next) = scheduler.pids_in_table_range(index, max, 4096);
        pids.extend(batch);
        if next <= index || next >= max {
            break;
        }
        index = next;
    }
    pids
}

/// Whether `pid` is in the process table (`erts_proc_lookup`).
pub(crate) fn process_alive(pid: Pid) -> bool {
    crate::erl_process::erts_scheduler_if_started().is_some_and(|scheduler| scheduler.lookup(pid))
}

/// Status of another process, derived from its scheduling state when asked.
// Port of erts/emulator/beam/erl_process.c:9304 (erts_process_state2status), OTP-29.1.1:
// erts reads the state word instead of having each process publish its status.
pub(crate) fn remote_status(pid: Pid) -> &'static str {
    let state = crate::erl_process::erts_scheduler_if_started()
        .and_then(|scheduler| scheduler.with_proc_state(pid, |state| state.load(Ordering::Acquire)))
        .unwrap_or(0);
    if state & crate::psflg::EXITING != 0 {
        return "exiting";
    }
    if crate::suspend::suspend_active(pid) {
        return "suspended";
    }
    if state & (crate::psflg::ACTIVE | crate::psflg::ACTIVE_SYS | crate::psflg::DIRTY_ACTIVE_SYS)
        != 0
    {
        "runnable"
    } else {
        "waiting"
    }
}
