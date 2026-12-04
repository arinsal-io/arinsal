#![allow(unsafe_code)]

//! Port of erts/emulator/beam/erl_msacc.c (erts_msacc_request, reply_msacc), OTP-29.1.1.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{
    ErtsSchedulerData, Inner, MessageNode, MsAccAction, MsAccSnapshot, Pid, Task,
    erts_schedule_multi_misc_aux_work, erts_send_message, ssi,
};
use crate::msacc;

struct ErtsMsAccReq<T: Task, F> {
    refc: AtomicUsize,
    inner: Arc<Inner<T>>,
    requester: Pid,
    action: Option<MsAccAction>,
    make_reply: F,
}

// Port of erts/emulator/beam/erl_msacc.c:342 (erts_msacc_request), OTP-29.1.1.
pub(super) fn request<T: Task, F>(
    esdp: &ErtsSchedulerData<T>,
    requester: Pid,
    action: Option<MsAccAction>,
    make_reply: F,
) -> usize
where
    F: Fn(Option<MsAccSnapshot>) -> MessageNode<T::Message> + Send + Sync + 'static,
{
    let managed = ssi::erts_no_aux_work_threads() as usize;
    let ptr = Box::into_raw(Box::new(ErtsMsAccReq {
        refc: AtomicUsize::new(managed),
        inner: Arc::clone(&esdp.run_queue),
        requester,
        action,
        make_reply,
    }));
    // SAFETY: all managed recipients have a reference. The current scheduler replies
    // synchronously and keeps its reference through the unmanaged replies.
    unsafe {
        erts_schedule_multi_misc_aux_work(true, 0, managed - 1, reply_msacc::<T, F>, ptr.cast());
    }

    let mut total = managed;
    if let Some(action) = action {
        msacc::erts_msacc_request_unmanaged(action);
    } else {
        let unmanaged = msacc::erts_msacc_gather_unmanaged();
        total += unmanaged.len();
        for snapshot in unmanaged {
            // SAFETY: the requester still holds its own reference to the shared work.
            let reply = unsafe { ((*ptr).make_reply)(Some(snapshot)) };
            let _ = erts_send_message(esdp, requester, requester, reply);
        }
    }
    // SAFETY: this is the requester's synchronous acknowledgement.
    unsafe { reply_msacc::<T, F>(ptr.cast()) };
    total
}

// Port of erts/emulator/beam/erl_msacc.c (reply_msacc), OTP-29.1.1.
unsafe fn reply_msacc<T: Task, F>(arg: *mut c_void)
where
    F: Fn(Option<MsAccSnapshot>) -> MessageNode<T::Message> + Send + Sync + 'static,
{
    let ptr = arg.cast::<ErtsMsAccReq<T, F>>();
    // SAFETY: request gave this reply one reference to the shared work.
    let request = unsafe { &*ptr };
    let snapshot = if let Some(action) = request.action {
        msacc::erts_msacc_apply_current_managed(action);
        None
    } else {
        Some(msacc::erts_msacc_gather_current_managed())
    };
    let mut reply = (request.make_reply)(snapshot);
    reply.set_from(request.requester.into());
    let _ = request
        .inner
        .erts_queue_message(request.requester, reply, None);
    if request.refc.fetch_sub(1, Ordering::AcqRel) == 1 {
        // SAFETY: all recipients finished using the request; this thread owns the box.
        drop(unsafe { Box::from_raw(ptr) });
    }
}
