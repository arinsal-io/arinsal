//! Port of erts/emulator/beam/erl_proc_sig_queue.c (misc aux work), OTP-29.1.1.

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free};
use arinsal_term::erl_proc_sig_queue::raw::{
    DeinstalledSignalBuffers, schedule_sigq_buffer_array_refc_dec,
};
use arinsal_term::{PsFlg, psflg};
use std::ffi::c_void;
use std::ptr::NonNull;

use super::mailbox::SigNotify;
use crate::erl_process::{need_dirty_sig_handling, sched_data_key};
use crate::{Pid, Priority, erts_proc_lookup};

const SCHD_SIG_NTFY: ErtsAlcType =
    ErtsAlcType::from_number(arinsal_alloc::types::type_value("SCHD_SIG_NTFY")).unwrap();
const DSIG_HNDL_NTFY: ErtsAlcType =
    ErtsAlcType::from_number(arinsal_alloc::types::type_value("DSIG_HNDL_NTFY")).unwrap();

// Port of erts/emulator/beam/erl_proc_sig_queue.c (ErtsSchedSignalNotify), OTP-29.1.1.
#[repr(C)]
struct ErtsSchedSignalNotify {
    pid: Pid,
    nmsig: i32,
    msig: i32,
}

/// Defer a recheck of the receiver's signal flags until the fetcher's locks are released.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1498 (erts_proc_sig_fetch__), OTP-29.1.1.
pub(super) fn schedule_sched_sig_notify(tid: usize, pid: Pid, notify: SigNotify) {
    let ssnp = erts_alloc(SCHD_SIG_NTFY, size_of::<ErtsSchedSignalNotify>())
        .cast::<ErtsSchedSignalNotify>();
    // SAFETY: the fresh allocation is word-aligned, sized for the request and unshared.
    unsafe {
        ssnp.as_ptr().write(ErtsSchedSignalNotify {
            pid,
            nmsig: i32::from(notify.nmsig),
            msig: i32::from(notify.msig),
        });
    }
    // SAFETY: sched_sig_notify takes sole ownership of ssnp and frees it.
    unsafe { crate::erts_schedule_misc_aux_work(tid, sched_sig_notify, ssnp.as_ptr().cast()) };
}

/// `sched_sig_notify`: notify the process unless the flags it was asked about are handled or
/// another thread set the active flag meanwhile.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1528-1564 (sched_sig_notify), OTP-29.1.1.
unsafe fn sched_sig_notify(arg: *mut c_void) {
    // SAFETY: the fetch published this SCHD_SIG_NTFY request for one invocation.
    let ssnp = unsafe { &*arg.cast::<ErtsSchedSignalNotify>() };
    sched_data_key::erts_get_scheduler_data(|esdp| {
        erts_proc_lookup(esdp, ssnp.pid, |proc| {
            let state = proc.proc_ref().proc_state().read_acqb();
            let mut nmsig = ssnp.nmsig != 0;
            let mut msig = ssnp.msig != 0;
            if nmsig
                && (!state.intersects(psflg::SIG_Q | psflg::NMSG_SIG_IN_Q)
                    || state.intersects(psflg::ACTIVE_SYS))
            {
                // Either already handled or someone else set the active-sys flag.
                nmsig = false;
            }
            if msig && state.intersects(psflg::ACTIVE) {
                // Someone else set the active flag.
                msig = false;
            }
            if nmsig {
                let enable = if msig { psflg::ACTIVE } else { PsFlg::EMPTY };
                proc.proc_ref().erts_proc_notify_new_sig(state, enable);
            } else if msig {
                proc.proc_ref().erts_proc_notify_new_message(0);
            }
        })
    });
    // SAFETY: this invocation owns the live SCHD_SIG_NTFY allocation.
    erts_free(SCHD_SIG_NTFY, unsafe { NonNull::new_unchecked(arg.cast()) });
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (ErtsDirtySignalHandlerNotification), OTP-29.1.1.
#[repr(C)]
struct ErtsDirtySignalHandlerNotification {
    pid: Pid,
    prio: i32,
}

/// Defer acquisition of the dirty signal handler's MSGQ lock until the caller holds no locks.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1063
// (erts_ensure_dirty_proc_signals_handled), OTP-29.1.1.
pub(super) fn schedule_dirty_signal_handler_notification(
    tid: usize,
    pid: Pid,
    prio: Option<Priority>,
) {
    let dshnp = erts_alloc(
        DSIG_HNDL_NTFY,
        size_of::<ErtsDirtySignalHandlerNotification>(),
    )
    .cast::<ErtsDirtySignalHandlerNotification>();
    // SAFETY: the fresh allocation is word-aligned, sized for the request and unshared.
    unsafe {
        dshnp.as_ptr().write(ErtsDirtySignalHandlerNotification {
            pid,
            prio: prio.map_or(-1, |prio| prio as i32),
        });
    }
    // SAFETY: delayed_notify_dirty_signal_handler takes sole ownership of dshnp and frees it.
    unsafe {
        crate::erts_schedule_misc_aux_work(
            tid,
            delayed_notify_dirty_signal_handler,
            dshnp.as_ptr().cast(),
        )
    };
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c:1016 (delayed_notify_dirty_signal_handler),
// OTP-29.1.1.
unsafe fn delayed_notify_dirty_signal_handler(arg: *mut c_void) {
    // SAFETY: the producer published this DSIG_HNDL_NTFY request for one invocation.
    let notification = unsafe { &*arg.cast::<ErtsDirtySignalHandlerNotification>() };
    sched_data_key::erts_get_scheduler_data(|esdp| {
        erts_proc_lookup(esdp, notification.pid, |proc| {
            let state = proc.proc_ref().proc_state().read_acqb();
            if need_dirty_sig_handling(state) {
                let prio =
                    (notification.prio >= 0).then(|| Priority::from_index(notification.prio as u8));
                super::enqueue::notify_dirty_signal_handler(notification.pid, state, prio);
            }
        });
    });
    // SAFETY: this invocation owns the live DSIG_HNDL_NTFY allocation.
    erts_free(DSIG_HNDL_NTFY, unsafe {
        NonNull::new_unchecked(arg.cast())
    });
}

/// Hand the installed reference to a normal scheduler's thread-progress cleanup list.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:10646
// (erts_proc_sig_queue_flush_and_deinstall_buffers), OTP-29.1.1.
pub(super) fn retire_signal_buffers(buffers: DeinstalledSignalBuffers) {
    let arg = buffers.into_raw().as_ptr().cast();
    if crate::erts_get_scheduler_id() != 0 {
        // SAFETY: this normal scheduler owns the deinstalled array's one cleanup reference.
        unsafe { schedule_sigq_buffer_array_refc_dec(arg) };
    } else {
        // SAFETY: the callback on scheduler 1 takes the deinstalled array's cleanup reference.
        unsafe { crate::erts_schedule_misc_aux_work(1, schedule_sigq_buffer_array_refc_dec, arg) };
    }
}
