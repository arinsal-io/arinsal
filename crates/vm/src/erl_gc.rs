//! Port of erts/emulator/beam/erl_gc.c, OTP-29.1.1: the collection entry points BeamAsm
//! generated code and the BIF return path call by symbol.

use crate::Process;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{THE_NON_VALUE, Term, exc};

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
    // BUMP_REDS(p, cost), and the scheduler's collection statistics
    // (erl_gc.c:922-932, garbage_collect).
    crate::natives::sys::after_collection(p, stats.collections, stats.words_reclaimed);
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
