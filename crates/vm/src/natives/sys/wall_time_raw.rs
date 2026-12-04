#![allow(unsafe_code)]

//! Port of erts/emulator/beam/erl_process.c (erts_sched_wall_time_request), OTP-29.1.1.

use std::ffi::c_void;
use std::sync::atomic::Ordering;

use super::{ErtsSchedWallTimeReq, reply_sched_wall_time};
use crate::Process;
use arinsal_sched::ErtsSchedulerData;

pub(super) fn request_replies(esdp: &ErtsSchedulerData<Process>, request: ErtsSchedWallTimeReq) {
    let ptr = Box::into_raw(Box::new(request));
    let schedulers = esdp.scheduler_count();
    if schedulers > 1 {
        // SAFETY: the request has one reference for each normal scheduler, including ours.
        unsafe {
            arinsal_sched::erts_schedule_multi_misc_aux_work(
                true,
                1,
                schedulers,
                reply_sched_wall_time_aux,
                ptr.cast(),
            );
        }
    }
    // SAFETY: the requester keeps a reference and replies synchronously.
    unsafe { reply(esdp, ptr) };
}

// Port of erts/emulator/beam/erl_process.c (reply_sched_wall_time), OTP-29.1.1.
unsafe fn reply_sched_wall_time_aux(arg: *mut c_void) {
    arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
        // SAFETY: request_replies gives this invocation one reference.
        unsafe { reply(esdp, arg.cast()) };
    })
    .expect("scheduler wall-time aux work runs on a scheduler thread");
}

unsafe fn reply(esdp: &ErtsSchedulerData<Process>, ptr: *mut ErtsSchedWallTimeReq) {
    // SAFETY: each scheduler keeps a reference through its reply.
    let request = unsafe { &*ptr };
    reply_sched_wall_time(esdp, request);
    if request.refc.fetch_sub(1, Ordering::AcqRel) == 1 {
        // SAFETY: all recipients finished using the request; this thread owns the box.
        drop(unsafe { Box::from_raw(ptr) });
    }
}
