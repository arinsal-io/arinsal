#![allow(unsafe_code)]

//! Port of erts/emulator/beam/erl_msacc.c (erts_msacc_request, reply_msacc), OTP-29.1.1.

use std::ffi::c_void;
use std::sync::atomic::Ordering;

use super::{ErtsMsAccReq, erts_schedule_multi_misc_aux_work};
use crate::msacc;

// Port of erts/emulator/beam/erl_msacc.c:342 (erts_msacc_request), OTP-29.1.1.
pub(super) fn request(request: ErtsMsAccReq) -> usize {
    let managed = request.refc.load(Ordering::Relaxed);
    let action = request.action;
    let ptr = Box::into_raw(Box::new(request));
    // SAFETY: all managed recipients have a reference. The current scheduler replies
    // synchronously and keeps its reference through the unmanaged replies.
    unsafe {
        erts_schedule_multi_misc_aux_work(true, 0, managed - 1, reply_msacc, ptr.cast());
    }

    let mut total = managed;
    if let Some(action) = action {
        msacc::erts_msacc_request_unmanaged(action);
    } else {
        let unmanaged = msacc::erts_msacc_gather_unmanaged();
        total += unmanaged.len();
        // SAFETY: the requester still holds its own reference to the shared request.
        let req = unsafe { &*ptr };
        for snapshot in &unmanaged {
            super::send_msacc_reply(Some(snapshot), req);
        }
    }
    // SAFETY: this is the requester's synchronous reply.
    unsafe { reply_msacc(ptr.cast()) };
    total
}

// Port of erts/emulator/beam/erl_msacc.c:276 (reply_msacc), OTP-29.1.1.
unsafe fn reply_msacc(arg: *mut c_void) {
    let ptr = arg.cast::<ErtsMsAccReq>();
    // SAFETY: request gave this reply one reference to the shared work.
    let request = unsafe { &*ptr };
    super::reply_msacc(request);
    if request.refc.fetch_sub(1, Ordering::AcqRel) == 1 {
        // SAFETY: all recipients finished using the request; this thread owns the box.
        drop(unsafe { Box::from_raw(ptr) });
    }
}
