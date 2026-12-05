#![allow(unsafe_code)]

//! Port of erts/emulator/beam/erl_process.c (erts_system_check_request), OTP-29.1.1.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{ErtsSchedulerData, ProcRef};
use arinsal_etf::OwnedTerm;

use crate::process::Message;

struct ErtsSystemCheckReq {
    refc: AtomicUsize,
    proc: ProcRef,
    reference: OwnedTerm,
}

pub(super) fn request_replies(esdp: &ErtsSchedulerData, reference: OwnedTerm) {
    let schedulers = esdp.scheduler_count();
    let request = Box::into_raw(Box::new(ErtsSystemCheckReq {
        refc: AtomicUsize::new(schedulers),
        proc: crate::erts_current_proc_ref(esdp),
        reference,
    }))
    .cast();
    // SAFETY: each selected scheduler has one reference, including the synchronous requester.
    unsafe {
        if schedulers > 1 {
            crate::erts_schedule_multi_misc_aux_work(
                true,
                1,
                schedulers,
                reply_system_check,
                request,
            );
        }
        reply_system_check(request);
    }
}

// Port of erts/emulator/beam/erl_process.c (reply_system_check), OTP-29.1.1.
unsafe fn reply_system_check(arg: *mut c_void) {
    let ptr = arg.cast::<ErtsSystemCheckReq>();
    // SAFETY: request_replies gives each recipient one reference to the shared request.
    let request = unsafe { &*ptr };
    let message = Message::from_owned(&request.reference).expect("system check reference fits");
    crate::erts_get_scheduler_data(|esdp| {
        let _ = crate::erts_queue_system_message(esdp, &request.proc, message);
    })
    .expect("system check replies run on normal schedulers");
    if request.refc.fetch_sub(1, Ordering::AcqRel) == 1 {
        // SAFETY: the last scheduler owns the original request box.
        drop(unsafe { Box::from_raw(ptr) });
    }
}
