#![allow(unsafe_code)]

//! Port of erts/emulator/beam/erl_gc.c (erts_gc_info_request), OTP-29.1.1.

use std::ffi::c_void;
use std::sync::atomic::Ordering;

use super::{ErtsGcInfoReq, Process, reply_gc_info};

// Port of erts/emulator/beam/erl_gc.c:3638 (erts_gc_info_request), OTP-29.1.1.
pub(super) fn request_replies(
    esdp: &arinsal_sched::ErtsSchedulerData<Process>,
    request: ErtsGcInfoReq,
    process: &mut Process,
) {
    let schedulers = esdp.scheduler_count();
    let ptr = Box::into_raw(Box::new(request));
    if schedulers > 1 {
        // SAFETY: the request's initial reference count covers all normal schedulers.
        unsafe {
            arinsal_sched::erts_schedule_multi_misc_aux_work(
                true,
                1,
                schedulers,
                reply_gc_info_aux,
                ptr.cast(),
            );
        }
    }
    // SAFETY: the requester owns its synchronous reply reference.
    unsafe { reply(esdp, ptr, Some(process)) };
}

// Port of erts/emulator/beam/erl_gc.c:3547 (reply_gc_info), OTP-29.1.1.
unsafe fn reply_gc_info_aux(arg: *mut c_void) {
    arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
        // SAFETY: request_replies gives this invocation one reference.
        unsafe { reply(esdp, arg.cast(), None) };
    })
    .expect("GC info aux work runs on a normal scheduler");
}

unsafe fn reply(
    esdp: &arinsal_sched::ErtsSchedulerData<Process>,
    ptr: *mut ErtsGcInfoReq,
    requester: Option<&mut Process>,
) {
    // SAFETY: each scheduler keeps the shared request alive until its reply.
    let request = unsafe { &*ptr };
    reply_gc_info(esdp, request, requester);
    if request.refc.fetch_sub(1, Ordering::AcqRel) == 1 {
        // SAFETY: the last recipient now owns the original request box.
        drop(unsafe { Box::from_raw(ptr) });
    }
}
