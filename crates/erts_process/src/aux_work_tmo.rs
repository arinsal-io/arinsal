// Port of erts/emulator/beam/erl_process.c (erts_early_init_scheduling,
// start_aux_work_timer, aux_work_timeout, erts_set_aux_work_timeout), OTP-29.1.1.

use crate::raw::timer_wheel::{AuxWorkTimer, aux_work_timeout};
use crate::{ErtsSchedulerData, erl_time_sup, ssi, with_head};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

/// `ERTS_SSI_AUX_WORK_SET_TMO` from erl_process.h.
pub const ERTS_SSI_AUX_WORK_SET_TMO: u32 = 1 << 12;
/// `ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK` from erl_process.h.
pub const ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK: u32 = 1 << 13;

#[repr(align(128))]
struct ErtsAuxWorkTmo {
    timer: AuxWorkTimer,
    initialized: AtomicBool,
    refc: AtomicI32,
    types: Box<[AtomicU32]>,
}

static AUX_WORK_TMO: OnceLock<ErtsAuxWorkTmo> = OnceLock::new();

/// Initialize timeout storage before the emulator allocators start.
pub fn erts_early_init_scheduling(max_no_aux_work_threads: usize) {
    AUX_WORK_TMO.get_or_init(|| ErtsAuxWorkTmo {
        timer: AuxWorkTimer::new(),
        initialized: AtomicBool::new(false),
        refc: AtomicI32::new(0),
        types: (0..max_no_aux_work_threads)
            .map(|_| AtomicU32::new(0))
            .collect(),
    });
}

fn aux_work_tmo() -> &'static ErtsAuxWorkTmo {
    AUX_WORK_TMO.get().expect("erts_early_init_scheduling ran")
}

/// Start the timer if there were requests before scheduler 1 created its wheel.
pub fn erts_aux_work_timeout_late_init(esdp: &ErtsSchedulerData) {
    let tmo = aux_work_tmo();
    tmo.initialized.store(true, Ordering::Release);
    if tmo.refc.load(Ordering::Acquire) != 0 {
        start_aux_work_timer(esdp);
    }
}

/// Enable or disable periodic work for an auxiliary thread and return its previous flags.
pub fn erts_set_aux_work_timeout(ix: usize, type_: u32, enable: bool) -> u32 {
    let tmo = aux_work_tmo();
    let slot = &tmo.types[ix];
    if !enable {
        let old = slot.fetch_and(!type_, Ordering::SeqCst);
        if old != 0 && old & !type_ == 0 {
            tmo.refc.fetch_sub(1, Ordering::Release);
        }
        return old;
    }
    let old = slot.fetch_or(type_, Ordering::SeqCst);
    if old == 0 && type_ != 0 && tmo.refc.fetch_add(1, Ordering::Acquire) == 0 {
        tmo.refc.fetch_add(1, Ordering::Acquire);
        if tmo.initialized.load(Ordering::Acquire) {
            with_head(|esdp| setup_aux_work_timer(Some(esdp)))
                .unwrap_or_else(|| setup_aux_work_timer(None));
        }
    }
    old
}

/// Set up the timer on the current scheduler's wheel, or notify scheduler 1.
pub fn setup_aux_work_timer(esdp: Option<&ErtsSchedulerData>) {
    if let Some(esdp) = esdp.filter(|esdp| esdp.timer_wheel.get().as_ref().is_some()) {
        start_aux_work_timer(esdp);
    } else {
        ssi::set_aux_work_flags_wakeup_nob(
            &ssi::aligned_sched_sleep_info()[1],
            ERTS_SSI_AUX_WORK_SET_TMO,
        );
    }
}

fn start_aux_work_timer(esdp: &ErtsSchedulerData) {
    let now = erl_time_sup::erts_get_monotonic_time(esdp) as i64;
    let pos = (now - 1).div_euclid(1_000_000) + 1001;
    esdp.timer_wheel
        .get()
        .as_ref()
        .expect("normal scheduler wheel")
        .set_timer(
            aux_work_tmo().timer.node(),
            aux_work_timeout,
            std::ptr::from_ref(esdp).cast_mut().cast(),
            pos,
        );
}

pub(crate) fn expire(esdp: &ErtsSchedulerData) {
    let tmo = aux_work_tmo();
    for (type_, ssi) in tmo
        .types
        .iter()
        .zip(ssi::aligned_sched_sleep_info())
        .take(esdp.worker_count + 1)
    {
        let type_ = type_.load(Ordering::Acquire);
        if type_ != 0 {
            ssi::set_aux_work_flags_wakeup_nob(ssi, type_);
        }
    }
    let refc = tmo.refc.load(Ordering::Relaxed);
    debug_assert!(refc >= 1);
    if refc != 1
        || tmo
            .refc
            .compare_exchange(1, 0, Ordering::Release, Ordering::Relaxed)
            .is_err()
    {
        start_aux_work_timer(esdp);
    }
}
