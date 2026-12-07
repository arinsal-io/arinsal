#![allow(unsafe_code)]

//! Port of erts/emulator/beam/erl_bif_trace.c (trace_delivered_1), OTP-29.1.1.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{ErtsSchedulerData, ProcRef};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::message::{MessageHeap, NodeFragment};
use arinsal_term::{Term, TermBuilder, atoms};

struct ErtsTraceDeliveredAll {
    proc: ProcRef,
    target: Term,
    ref_ids: [u32; 3],
    refc: AtomicUsize,
}

pub(super) fn schedule(esdp: &ErtsSchedulerData, target: Term, ref_ids: [u32; 3]) {
    debug_assert!(target.is_immed());
    let bytes = size_of::<ErtsTraceDeliveredAll>();
    let block = erts_alloc_fnf(ErtsAlcType::MISC_AUX_WORK, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::MISC_AUX_WORK, bytes));
    let ptr = block.cast::<ErtsTraceDeliveredAll>().as_ptr();
    let schedulers = esdp.scheduler_count();
    // SAFETY: the aligned block holds one request, with one acknowledgement per scheduler.
    unsafe {
        ptr.write(ErtsTraceDeliveredAll {
            proc: crate::erts_current_proc_ref(esdp),
            target,
            ref_ids,
            refc: AtomicUsize::new(schedulers),
        });
        crate::erts_schedule_multi_misc_aux_work(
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
    const REF_WORDS: usize = 3; // ERTS_REF_THING_SIZE
    let ptr = arg.cast::<ErtsTraceDeliveredAll>();
    // SAFETY: the request remains allocated until all schedulers acknowledge it.
    let refc = unsafe { &(*ptr).refc };
    if refc.fetch_sub(1, Ordering::AcqRel) == 1 {
        // SAFETY: the last scheduler owns the initialized request and its original block.
        let reply = unsafe { ptr.read() };
        let mut bp = NodeFragment::new_message_buffer(4 + REF_WORDS);
        let msg = {
            let mut hp = bp.fragment_mut();
            let mut builder = TermBuilder::new(&mut hp);
            let ref_copy = builder.local_ref(reply.ref_ids);
            builder.tuple3(Term::atom(atoms::TRACE_DELIVERED), reply.target, ref_copy)
        };
        let pid = reply.proc.pid();
        crate::erl_trace::send_sys_msg_proc(pid, pid, (msg, Some(MessageHeap::Node(bp))));
        erts_free(
            ErtsAlcType::MISC_AUX_WORK,
            NonNull::new(ptr.cast()).unwrap(),
        );
    }
}
