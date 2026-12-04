#![allow(unsafe_code)]

//! Port of erts/emulator/beam/erl_bif_trace.c (trace_delivered_1), OTP-29.1.1.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_etf::OwnedTerm;
use arinsal_sched::{ErtsSchedulerData, ProcRef};

use crate::{Process, process::Message};

struct ErtsTraceDeliveredAll {
    proc: ProcRef<Process>,
    reply: OwnedTerm,
    refc: AtomicUsize,
}

pub(super) fn schedule(esdp: &ErtsSchedulerData<Process>, reply: OwnedTerm) {
    let bytes = size_of::<ErtsTraceDeliveredAll>();
    let block = erts_alloc_fnf(ErtsAlcType::MISC_AUX_WORK, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::MISC_AUX_WORK, bytes));
    let ptr = block.cast::<ErtsTraceDeliveredAll>().as_ptr();
    let schedulers = esdp.scheduler_count();
    // SAFETY: the aligned block holds one request, with one acknowledgement per scheduler.
    unsafe {
        ptr.write(ErtsTraceDeliveredAll {
            proc: arinsal_sched::erts_current_proc_ref(esdp),
            reply,
            refc: AtomicUsize::new(schedulers),
        });
        arinsal_sched::erts_schedule_multi_misc_aux_work(
            false,
            1,
            schedulers,
            reply_trace_delivered_all,
            ptr.cast(),
        );
    }
}

// Port of erts/emulator/beam/erl_bif_trace.c:3875 (reply_trace_delivered_all), OTP-29.1.1.
unsafe fn reply_trace_delivered_all(arg: *mut c_void) {
    let ptr = arg.cast::<ErtsTraceDeliveredAll>();
    // SAFETY: the request remains allocated until all schedulers acknowledge it.
    let refc = unsafe { &(*ptr).refc };
    if refc.fetch_sub(1, Ordering::AcqRel) == 1 {
        // SAFETY: the last scheduler owns the initialized request and its original block.
        let reply = unsafe { ptr.read() };
        let message = Message::system_message_owned(&reply.reply).expect("trace reply fits");
        let pid = reply.proc.pid();
        crate::erl_trace::send_sys_msg_proc(pid, pid, message);
        erts_free(
            ErtsAlcType::MISC_AUX_WORK,
            NonNull::new(ptr.cast()).unwrap(),
        );
    }
}
