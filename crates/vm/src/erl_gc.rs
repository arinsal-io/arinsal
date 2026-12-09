//! Port of erts/emulator/beam/erl_gc.c, OTP-29.1.1: the collection entry points BeamAsm
//! generated code and the BIF return path call by symbol, and `erts_heap_sizes`.

use crate::{ErtsSchedulerData, ProcRef};
use crate::{Process, process::Message};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{HeapAlloc, MAX_SMALL, THE_NON_VALUE, Term, TermBuilder, atoms, exc};
use std::sync::atomic::{AtomicUsize, Ordering};

mod raw;

/// `erlang:system_info(heap_sizes)`: the heap size table as a list of smalls.
// Port of erts/emulator/beam/erl_gc.c:353 (erts_heap_sizes), OTP-29.1.1.
pub(crate) fn erts_heap_sizes(p: &mut crate::CP<'_>) -> Term {
    let sizes = arinsal_term::heap_sizes();
    let mut reservation = arinsal_term::HeapReservation::new(p.heap_mut(), 2 * sizes.len());
    let mut builder = TermBuilder::new(&mut reservation);
    let mut list = Term::NIL;
    for &size in sizes.iter().rev() {
        // The capped 64-bit erts table fits in small terms.
        list = builder.cons(Term::make_small(size as i64), list);
    }
    debug_assert_eq!(reservation.cursor(), reservation.limit());
    list
}

/// `ERTS_MAX_HEAP_SIZE_MAP_SZ` (erl_gc.h): a four-key flat map and its key tuple.
pub(crate) const ERTS_MAX_HEAP_SIZE_MAP_SZ: usize = 2 * 4 + 1 + 3;

/// `erts_max_heap_size_map(factory, max_heap_size, max_heap_flags)`: the
/// `#{error_logger, include_shared_binaries, kill, size}` map of `limit`, built by the
/// factory in `ERTS_MAX_HEAP_SIZE_MAP_SZ` words.
// Port of erts/emulator/beam/erl_gc.c:3807 (erts_max_heap_size_map), OTP-29.1.1.
pub(crate) fn erts_max_heap_size_map(
    factory: &mut arinsal_term::HeapFactory,
    heap: &mut arinsal_term::ProcessHeap,
    limit: crate::process::MaxHeap,
) -> Term {
    let bool_atom = |flag: bool| Term::atom(if flag { atoms::TRUE } else { atoms::FALSE });
    // The C arrays are already in flatmap atom order; the key tuple and the map share one
    // factory reservation in `erts_map_from_ks_and_vs`.
    let keys = [
        Term::atom(atoms::ERROR_LOGGER),
        Term::atom(atoms::INCLUDE_SHARED_BINARIES),
        Term::atom(atoms::KILL),
        Term::atom(atoms::SIZE),
    ];
    let values = [
        bool_atom(limit.log),
        bool_atom(limit.include_shared_binaries),
        bool_atom(limit.kill),
        Term::make_small(i64::try_from(limit.size).expect("a heap size fits i64")),
    ];
    factory
        .produce(heap, ERTS_MAX_HEAP_SIZE_MAP_SZ, 0, |block| {
            block.flatmap_from_arrays(&keys, &values)
        })
        .expect("the factory reserves the words it builds")
}

/// The global size and flags used by `erts_max_heap_size` and `erl_create_process`.
pub(crate) fn max_heap_size() -> crate::process::MaxHeap {
    crate::process::MaxHeap::from_size_and_flags(
        crate::erl_init::H_MAX_SIZE.load(Ordering::Relaxed),
        crate::erl_init::H_MAX_FLAGS.load(Ordering::Relaxed),
    )
}

/// Apply the signed global floor before rounding the requested process minimum.
// Port of erts/emulator/beam/erl_process.c (erts_parse_spawn_opts) and bif.c (process_flag_2), OTP-29.1.1.
pub(crate) fn process_heap_minimum(requested: i64, floor: i32) -> usize {
    if requested < i64::from(floor) {
        floor as usize
    } else {
        arinsal_term::erts_next_heap_size(requested as usize, 0)
    }
}

// Port of erts/emulator/beam/erl_gc.c (ErtsGCInfoReq), OTP-29.1.1.
struct ErtsGcInfoReq {
    refc: AtomicUsize,
    proc: ProcRef,
    reference: [u32; 3],
    req_sched: usize,
}

/// Request the local GC totals of each normal scheduler.
// Port of erts/emulator/beam/erl_gc.c:3617-3646 (erts_gc_info_request), OTP-29.1.1.
pub(crate) fn erts_gc_info_request(p: &mut crate::CP<'_>, esdp: &ErtsSchedulerData) -> Term {
    // Port of erts/emulator/beam/erl_gc.c:3626 (erts_gc_info_request), OTP-29.1.1.
    let term = crate::natives::erl_bif_unique::erts_make_ref(p);
    let reference = term
        .local_ref_numbers()
        .expect("erts_make_ref returns an ordinary local reference");
    let schedulers = esdp.scheduler_count();
    let request = ErtsGcInfoReq {
        refc: AtomicUsize::new(schedulers),
        proc: crate::erts_current_proc_ref(esdp),
        reference,
        req_sched: esdp.no(),
    };
    raw::request_replies(esdp, request, p);
    term
}

// Port of erts/emulator/beam/erl_gc.c:3547-3614 (reply_gc_info), OTP-29.1.1.
fn reply_gc_info(
    esdp: &ErtsSchedulerData,
    request: &ErtsGcInfoReq,
    requester: Option<*mut Process>,
) {
    let receiver = &request.proc;
    let (collections, reclaimed) = esdp.gc_info(request.req_sched);
    let words = 3
        + 4
        + 3
        + 2 * usize::from(collections > MAX_SMALL as u64)
        + 2 * usize::from(reclaimed > MAX_SMALL as u64);
    let from = Term::atom(atoms::SYSTEM);
    Message::alloc_message_heap(
        receiver,
        requester,
        from,
        words,
        |heap| build_gc_info_reply(heap, request.reference, esdp.no(), collections, reclaimed),
        |node, locks| {
            let _ = crate::erts_queue_message(esdp, receiver, locks, node);
        },
    );
}

// Port of erts/emulator/beam/erl_gc.c:3583-3594 (reply_gc_info), OTP-29.1.1.
fn build_gc_info_reply(
    heap: &mut (impl HeapAlloc + ?Sized),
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
    p: &mut crate::CP<'_>,
    live_hf_end: usize,
    result: u64,
    regs: &mut [Term],
    arity: usize,
) -> u64 {
    let live_hf_end = if p.heap().abi.mbuf.is_empty() {
        arinsal_term::raw::INVALID_HFRAG_PTR
    } else {
        live_hf_end
    };
    // Port of erl_gc.c:428-445: `if (p->flags & (F_HIBERNATE_SCHED | F_DISABLE_GC))`.
    // Hibernate must not be followed by an ordinary GC; F_DISABLE_GC still books live_hf_end
    // on the first trap.
    let gc_disabled = !p.heap().gc_enabled();
    if p.process().hibernate_sched() || gc_disabled {
        if gc_disabled && result == THE_NON_VALUE && p.heap().abi.exc.freason == exc::TRAP {
            p.heap_mut().save_live_frags_mark(live_hf_end);
        }
        return result;
    }
    let (stats, result) = if result == THE_NON_VALUE {
        let live = if p.heap().abi.exc.freason == exc::TRAP {
            usize::from(p.heap().abi.arity)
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
        let result = if p.process().erts_c_p_state_exiting() {
            THE_NON_VALUE
        } else {
            crate::native_hooks::raw(val[0])
        };
        (stats, result)
    };
    p.bump_gc_reds(stats.reductions);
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
    let p = &mut crate::CP::bif_p(c_p);
    let nobj = usize::try_from(nobj).expect("erts_garbage_collect_nobump: nobj >= 0");
    crate::raw::beam_common_ffi::with_mut_terms(objv, nobj, |roots| {
        p.garbage_collect_nobump(roots, need, fcalls)
    })
    .expect("erts_garbage_collect_nobump: objv holds nobj registers")
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsGarbageCollectNobumpFn =
    erts_garbage_collect_nobump;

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

    #[test]
    fn bif_epilogue_charges_one_reduction_when_gc_is_delayed_without_need() {
        let _node = crate::boot::test_node();
        let mut process = crate::boot::test_empty_process();
        process
            .heap
            .set_flag(arinsal_term::pflags::F_DELAY_GC, true);
        process.heap.abi.fcalls = 37;
        let result = Term::atom(atoms::OK).tagged_word();
        similar_asserts::assert_eq!(
            erts_gc_after_bif_call_lhf(&mut process.c_p(), 0, result, &mut [], 0),
            result
        );
        similar_asserts::assert_eq!(process.heap.abi.fcalls, 36);
    }
}
