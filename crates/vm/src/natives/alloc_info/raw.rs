#![allow(unsafe_code)]

//! Port of erts/emulator/beam/erl_alloc.c (erts_request_alloc_info), OTP-29.1.1.

use std::ffi::c_void;
use std::sync::atomic::Ordering;

use super::{ErtsAllocInfoReq, send_alloc_info_reply};

// Port of erts/emulator/beam/erl_alloc.c:3434 (erts_request_alloc_info), OTP-29.1.1.
pub(super) fn request_replies(last_tid: usize, request: ErtsAllocInfoReq) {
    let arg = Box::into_raw(Box::new(request)).cast();
    // SAFETY: the initial reference count covers every recipient, including the requester
    // whose synchronous reply runs after the other requests have been published.
    unsafe {
        if last_tid > 1 {
            arinsal_sched::erts_schedule_multi_misc_aux_work(
                true,
                1,
                last_tid,
                reply_alloc_info,
                arg,
            );
        }
        reply_alloc_info(arg);
    }
}

// Port of erts/emulator/beam/erl_alloc.c (reply_alloc_info), OTP-29.1.1.
unsafe fn reply_alloc_info(arg: *mut c_void) {
    let ptr = arg.cast::<ErtsAllocInfoReq>();
    // SAFETY: every recipient retains the shared request through its reply.
    let request = unsafe { &*ptr };
    send_alloc_info_reply(request);
    if request.refc.fetch_sub(1, Ordering::AcqRel) == 1 {
        // SAFETY: the last recipient has exclusive ownership of the original request box.
        drop(unsafe { Box::from_raw(ptr) });
    }
}
