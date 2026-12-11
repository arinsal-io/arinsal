#![allow(unsafe_code)]

//! Port of erts/emulator/beam/erl_process.c (ErtsSystemCheckReq, reply_system_check,
//! erts_system_check_request), OTP-29.1.1.

use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{ErtsSchedulerData, ProcRef};
use arinsal_term::{Term, atoms, nc_heap_size, store_nc};

const REF_WORDS: usize = 3; // ERTS_REF_THING_SIZE

// Port of erts/emulator/beam/erl_process.c:1188 (ErtsSystemCheckReq), OTP-29.1.1.
struct ErtsSystemCheckReq {
    proc: ProcRef,
    reference: Term,
    ref_heap: [MaybeUninit<u64>; REF_WORDS],
    req_sched: usize,
    refc: AtomicUsize,
}

// Port of erts/emulator/beam/erl_process.c:1459 (erts_system_check_request), OTP-29.1.1.
pub(super) fn request_replies(esdp: &ErtsSchedulerData, reference: Term) {
    debug_assert_eq!(nc_heap_size(reference), REF_WORDS);
    let schedulers = esdp.scheduler_count();
    let req_sched = esdp.no();
    let req_ptr = Box::into_raw(Box::new(ErtsSystemCheckReq {
        proc: crate::erts_current_proc_ref(esdp),
        reference: Term::NON_VALUE,
        ref_heap: [MaybeUninit::uninit(); REF_WORDS],
        req_sched,
        refc: AtomicUsize::new(schedulers),
    }));
    // SAFETY: `req_ptr` is exclusively owned at its final heap address before publication,
    // and `reference` is a live ordinary local reference (`ERTS_REF_THING_SIZE` words).
    unsafe {
        let req = &mut *req_ptr;
        let mut ref_heap = arinsal_term::raw::BlockHeap::over_uninit(&mut req.ref_heap);
        req.reference = store_nc(reference, &mut ref_heap);
    }
    let request = req_ptr.cast::<c_void>();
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

// Port of erts/emulator/beam/erl_process.c:1424 (reply_system_check), OTP-29.1.1.
unsafe fn reply_system_check(arg: *mut c_void) {
    let ptr = arg.cast::<ErtsSystemCheckReq>();
    // SAFETY: request_replies gives each recipient one reference to the shared request.
    let request = unsafe { &*ptr };
    crate::erts_get_scheduler_data(|esdp| {
        let current =
            (esdp.no() == request.req_sched).then(|| request.proc.ptr().as_non_null().as_ptr());
        let mut rp_locks = if current.is_some() {
            crate::ERTS_PROC_LOCK_MAIN
        } else {
            0
        };
        let (mut mp, mut hp) =
            crate::erts_alloc_message_heap(&request.proc, &mut rp_locks, REF_WORDS);
        let msg = hp.build(&mut mp, REF_WORDS, |hp| store_nc(request.reference, hp));
        crate::erts_queue_message(
            &request.proc,
            rp_locks,
            mp,
            msg,
            Term::atom(atoms::SYSTEM),
            None,
        );
        drop(hp);
    })
    .expect("system check replies run on normal schedulers");
    if request.refc.fetch_sub(1, Ordering::AcqRel) == 1 {
        // SAFETY: the last scheduler owns the original request box.
        drop(unsafe { Box::from_raw(ptr) });
    }
}
