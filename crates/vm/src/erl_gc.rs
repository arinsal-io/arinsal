//! Port of erts/emulator/beam/erl_gc.c, OTP-29.1.1: the collection entry points BeamAsm
//! generated code and the BIF return path call by symbol.

use crate::{Process, process::Message};
use arinsal_beamasm::ProcessHeader;
use arinsal_sched::{ErtsSchedulerData, Payload, ProcRef, psflg};
use arinsal_term::{
    HeapAlloc, MAX_SMALL, ProcessHeapHandle, THE_NON_VALUE, Term, TermBuilder, atoms, exc,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;

// Port of erts/emulator/beam/erl_gc.c (ErtsGCInfoReq), OTP-29.1.1.
struct ErtsGcInfoReq {
    proc: ProcRef<Process>,
    reference: [u32; 3],
    req_sched: usize,
}

/// Request the local GC totals of each normal scheduler.
// Port of erts/emulator/beam/erl_gc.c:3617-3646 (erts_gc_info_request), OTP-29.1.1.
pub(crate) fn erts_gc_info_request(
    process: &mut Process,
    esdp: &ErtsSchedulerData<Process>,
) -> Term {
    let reference = esdp.erts_sched_make_ref_in_array();
    let term = Term::local_ref(&mut ProcessHeapHandle(&mut process.heap), reference);
    let request = Arc::new(ErtsGcInfoReq {
        proc: arinsal_sched::erts_current_proc_ref(esdp),
        reference,
        req_sched: esdp.no(),
    });
    let schedulers = esdp.scheduler_count();
    if schedulers > 1 {
        let other_schedulers = Arc::clone(&request);
        arinsal_sched::erts_schedule_multi_misc_aux_work_tids(
            esdp,
            true,
            1,
            schedulers,
            move || {
                arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
                    reply_gc_info(esdp, &other_schedulers, None);
                })
                .expect("GC info aux work runs on a normal scheduler");
            },
        );
    }
    reply_gc_info(esdp, &request, Some(process));
    term
}

// Port of erts/emulator/beam/erl_gc.c:3547-3614 (reply_gc_info), OTP-29.1.1.
fn reply_gc_info(
    esdp: &ErtsSchedulerData<Process>,
    request: &ErtsGcInfoReq,
    requester: Option<&mut Process>,
) {
    let receiver = &request.proc;
    let (collections, reclaimed) = esdp.gc_info(request.req_sched);
    let words = 3
        + 4
        + 3
        + 2 * usize::from(collections > MAX_SMALL as u64)
        + 2 * usize::from(reclaimed > MAX_SMALL as u64);
    let from = Term::atom(atoms::SYSTEM);
    let state = receiver.proc_state().load(Ordering::Relaxed);
    let try_on_heap = |process: &mut Process, state| {
        if !crate::process::erts_try_alloc_message_on_heap(process, state, words) {
            return Some(state);
        }
        let term = build_gc_info_reply(
            &mut process.heap,
            request.reference,
            esdp.no(),
            collections,
            reclaimed,
        );
        crate::trace_bp::adjust_memory_break(process, -(words as i64));
        let node =
            arinsal_sched::plain_event_node(from, Payload::Message(Message::immediate(term)));
        let _ = arinsal_sched::erts_queue_proc_message(esdp, receiver, node);
        None
    };
    let fragment_state = if let Some(process) = requester {
        try_on_heap(process, state)
    } else if state & (psflg::OFF_HEAP_MSGQ | psflg::VOLATILE_HEAP) == 0 {
        arinsal_sched::erts_proc_trylock_main(receiver, try_on_heap).unwrap_or(Some(state))
    } else {
        Some(state)
    };
    if let Some(state) = fragment_state {
        let node = Message::alloc_message_fragment(
            from,
            words,
            state & psflg::OFF_HEAP_MSGQ != 0,
            |heap| build_gc_info_reply(heap, request.reference, esdp.no(), collections, reclaimed),
        );
        let _ = arinsal_sched::erts_queue_proc_message(esdp, receiver, node);
    }
}

// Port of erts/emulator/beam/erl_gc.c:3583-3594 (reply_gc_info), OTP-29.1.1.
fn build_gc_info_reply(
    heap: &mut impl HeapAlloc,
    reference: [u32; 3],
    scheduler: usize,
    collections: u64,
    reclaimed: u64,
) -> Term {
    let reference = Term::local_ref(heap, reference);
    let mut builder = TermBuilder::new(heap);
    let collections = builder.int_from_u64(collections);
    let reclaimed = builder.int_from_u64(reclaimed);
    let scheduler = Term::small(scheduler as i64).expect("scheduler id is a small integer");
    let row = builder.tuple3(scheduler, collections, reclaimed);
    builder.tuple2(reference, row)
}

/// `erts_gc_after_bif_call_lhf(p, live_hf_end, result, regs, arity)`: collects after a BIF
/// whose result left a collection desired. A term result is the only root and is returned
/// moved; the non-value keeps `regs[..arity]` live (`c_p->arity` registers after a trap).
// Port of erts/emulator/beam/erl_gc.c:418-478 (erts_gc_after_bif_call_lhf), OTP-29.1.1.
pub(crate) fn erts_gc_after_bif_call_lhf(
    p: &mut Process,
    live_hf_end: usize,
    result: u64,
    regs: &mut [Term],
    arity: usize,
) -> u64 {
    // `if (!p->mbuf) live_hf_end = ERTS_INVALID_HFRAG_PTR` is applied where the collection
    // takes the mark (ProcessHeap::gc_live_hf_end).
    // Port of erl_gc.c:428-445: `if (p->flags & (F_HIBERNATE_SCHED | F_DISABLE_GC))`.
    // Hibernate must not be followed by an ordinary GC; F_DISABLE_GC still books live_hf_end
    // on the first trap.
    let gc_disabled = !p.heap.gc_enabled();
    if p.hibernate_sched() || gc_disabled {
        if gc_disabled && result == THE_NON_VALUE && p.heap.abi.exc.freason == exc::TRAP {
            p.heap.save_live_frags_mark(live_hf_end);
        }
        return result;
    }
    let (stats, mut result) = if result == THE_NON_VALUE {
        let live = if p.heap.abi.exc.freason == exc::TRAP {
            usize::from(p.heap.abi.arity)
        } else {
            arity
        };
        (
            p.collect_heap_roots_objv(live_hf_end, &mut regs[..live], &mut [], 0),
            THE_NON_VALUE,
        )
    } else {
        let mut val = [crate::native_hooks::from_raw(result)];
        let stats = p.collect_heap_roots_objv(live_hf_end, &mut [], &mut val, 0);
        (stats, crate::native_hooks::raw(val[0]))
    };
    // BUMP_REDS(p, cost).
    p.charge_gc_stats(&stats);
    if result != THE_NON_VALUE && p.erts_c_p_state_exiting() {
        // Port of erts/emulator/beam/erl_gc.c:465-469
        // (erts_gc_after_bif_call_lhf): a collection may kill the process, so its BIF result
        // must not return to generated code.
        result = THE_NON_VALUE;
    }
    result
}

/// Collects without changing the process reduction count and returns reductions spent.
// Port of erts/emulator/beam/erl_gc.c:967-980 (erts_garbage_collect_nobump), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_garbage_collect_nobump(
    c_p: *mut ProcessHeader,
    need: usize,
    objv: *mut u64,
    nobj: i32,
    fcalls: i32,
) -> i32 {
    let Some(process) = crate::native_hooks::enter_runtime(c_p) else {
        return 0;
    };
    // `garbage_collect(p, ..., fcalls, ...)` takes the reductions left from the caller, whose
    // FCALLS lives in a register; a delayed collection (delay_garbage_collection) reads them
    // from `p->fcalls` here.
    process.heap.abi.fcalls = fcalls;
    let nobj = usize::try_from(nobj).expect("erts_garbage_collect_nobump: nobj >= 0");
    if process.gc_must_fetch_signals() {
        arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
            arinsal_sched::RunCtx::with_current(esdp, |ctx| process.fetch_signals(ctx))
        })
        .expect("erts_garbage_collect_nobump runs with scheduler data");
    }
    let reds = crate::raw::beam_common_ffi::with_mut_terms(objv, nobj, |roots| {
        process.ensure_uncharged(need, roots)
    })
    .expect("erts_garbage_collect_nobump: objv holds nobj registers");
    i32::try_from(reds).unwrap_or(i32::MAX).min(fcalls.max(0))
}

/// `ARINSAL_GC_STRESS=1`: every process is spawned with the smallest heap, so collections
/// run as often as possible (erts' `ERTS_GC_DEBUG` builds force the same pressure).
pub(crate) fn gc_stress_enabled() -> bool {
    static GC_STRESS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *GC_STRESS.get_or_init(|| {
        std::env::var_os("ARINSAL_GC_STRESS").as_deref() == Some(std::ffi::OsStr::new("1"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn garbage_collection_symbol_signature_matches_otp() {
        let _: extern "C" fn(*mut ProcessHeader, usize, *mut u64, i32, i32) -> i32 =
            erts_garbage_collect_nobump;
    }
}
