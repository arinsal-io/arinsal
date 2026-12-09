#![allow(unsafe_code)]

//! Port of erts/emulator/beam/io.c (erts_request_io_bytes, reply_io_bytes), OTP-29.1.1: the
//! request shared by every normal scheduler's aux work.

use std::ffi::c_void;
use std::sync::atomic::Ordering;

use super::{ErtsIOBytesReq, Process, reply_io_bytes};

// Port of erts/emulator/beam/io.c:5013-5021 (erts_request_io_bytes), OTP-29.1.1.
pub(super) fn request_replies(
    esdp: &crate::ErtsSchedulerData,
    req: ErtsIOBytesReq,
    c_p: &mut crate::CP<'_>,
) {
    let schedulers = esdp.scheduler_count();
    let ptr = Box::into_raw(Box::new(req));
    if schedulers > 1 {
        // SAFETY: `req->refc` starts at erts_no_schedulers: one reference per scheduler.
        unsafe {
            crate::erts_schedule_multi_misc_aux_work(
                true,
                1,
                schedulers,
                reply_io_bytes_aux,
                ptr.cast(),
            );
        }
    }
    // SAFETY: the calling scheduler owns its own reference.
    unsafe { reply(esdp, ptr, Some(c_p.as_ptr())) };
}

// Port of erts/emulator/beam/io.c:4938 (reply_io_bytes as misc aux work), OTP-29.1.1.
unsafe fn reply_io_bytes_aux(arg: *mut c_void) {
    crate::erts_get_scheduler_data(|esdp| {
        // SAFETY: request_replies gives this invocation one reference.
        unsafe { reply(esdp, arg.cast(), None) };
    })
    .expect("io bytes aux work runs on a normal scheduler");
}

// Port of erts/emulator/beam/io.c:4987-4989 (reply_io_bytes: the refc release), OTP-29.1.1.
unsafe fn reply(
    esdp: &crate::ErtsSchedulerData,
    ptr: *mut ErtsIOBytesReq,
    requester: Option<*mut Process>,
) {
    // SAFETY: each scheduler keeps the shared request alive until its reply.
    let req = unsafe { &*ptr };
    reply_io_bytes(esdp, req, requester);
    if req.refc.fetch_sub(1, Ordering::AcqRel) == 1 {
        // SAFETY: the last scheduler owns the request box (erts_free(ERTS_ALC_T_IOB_REQ)).
        drop(unsafe { Box::from_raw(ptr) });
    }
}
