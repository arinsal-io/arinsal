//! The aux work timeout: aux work that runs once a second on the threads that ask for it,
//! driven by one timer on scheduler 1's timer wheel while anyone asks.
// Port of erts/emulator/beam/erl_process.c (ErtsAuxWorkTmo, aux_work_tmo,
// aux_work_timeout_early_init, erts_aux_work_timeout_late_init, erts_set_aux_work_timeout),
// OTP-29.1.1. The timer and flag halves that need the runtime (start_aux_work_timer,
// aux_work_timeout, setup_aux_work_timer) are on `Inner` in lib.rs.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

/// `ErtsAuxWorkTmo`: `type[ix]` holds the aux work flags thread `ix` wants set on each
/// timeout; `refc` counts the threads with a non-zero type, plus one while the timer runs.
pub(crate) struct ErtsAuxWorkTmo {
    initialized: AtomicBool,
    refc: AtomicI32,
    types: Box<[AtomicU32]>,
}

/// `aux_work_tmo`: one per emulator, allocated before the allocators start.
static AUX_WORK_TMO: OnceLock<ErtsAuxWorkTmo> = OnceLock::new();

/// `aux_work_timeout_early_init(max_no_aux_work_threads)`; a later runtime in the same
/// process keeps the first allocation, as it keeps the allocator instances indexed into it.
pub(crate) fn aux_work_timeout_early_init(max_no_aux_work_threads: usize) {
    AUX_WORK_TMO.get_or_init(|| ErtsAuxWorkTmo {
        initialized: AtomicBool::new(false),
        refc: AtomicI32::new(0),
        types: (0..max_no_aux_work_threads)
            .map(|_| AtomicU32::new(0))
            .collect(),
    });
}

fn aux_work_tmo() -> &'static ErtsAuxWorkTmo {
    AUX_WORK_TMO
        .get()
        .expect("aux_work_timeout_early_init runs in erts_init_scheduling")
}

/// `erts_aux_work_timeout_late_init`: scheduler 1 has its timer wheel; returns whether the
/// timer must be started now (`refc` already counted while the wheel was missing).
pub(crate) fn erts_aux_work_timeout_late_init() -> bool {
    let tmo = aux_work_tmo();
    tmo.initialized.store(true, Ordering::Release);
    tmo.refc.load(Ordering::Acquire) != 0
}

/// `erts_set_aux_work_timeout(ix, type, enable)` up to its `setup_aux_work_timer` call:
/// returns the old type of `ix` and whether the caller has to set up the timer.
pub(crate) fn erts_set_aux_work_timeout(ix: usize, type_: u32, enable: bool) -> (u32, bool) {
    let tmo = aux_work_tmo();
    let slot = &tmo.types[ix];
    if !enable {
        let old = slot.fetch_and(!type_, Ordering::SeqCst);
        if old != 0 && old & !type_ == 0 {
            tmo.refc.fetch_sub(1, Ordering::Release);
        }
        return (old, false);
    }
    let old = slot.fetch_or(type_, Ordering::SeqCst);
    let mut setup = false;
    if old == 0 && type_ != 0 {
        let refc = tmo.refc.fetch_add(1, Ordering::Acquire) + 1;
        if refc == 1 {
            // The timer's own reference.
            tmo.refc.fetch_add(1, Ordering::Acquire);
            setup = tmo.initialized.load(Ordering::Acquire);
        }
    }
    (old, setup)
}

/// The `type[i]` of each thread `0..=no_schedulers` (`aux_work_timeout` loop).
pub(crate) fn aux_work_timeout_types(no_schedulers: usize) -> impl Iterator<Item = (usize, u32)> {
    aux_work_tmo()
        .types
        .iter()
        .take(no_schedulers + 1)
        .enumerate()
        .map(|(ix, type_)| (ix, type_.load(Ordering::Acquire)))
        .filter(|(_, type_)| *type_ != 0)
}

/// The end of `aux_work_timeout`: drops the timer's reference when it is the last one;
/// returns whether the timer must run again.
pub(crate) fn aux_work_timeout_rearm() -> bool {
    let tmo = aux_work_tmo();
    let refc = tmo.refc.load(Ordering::Relaxed);
    debug_assert!(refc >= 1);
    refc != 1
        || tmo
            .refc
            .compare_exchange(1, 0, Ordering::Release, Ordering::Relaxed)
            .is_err()
}
