// Port of erts/emulator/beam/erl_process.c (aux_work_timeout_early_init,
// start_aux_work_timer, aux_work_timeout, erts_set_aux_work_timeout), OTP-29.1.1.

pub use crate::raw::timer_wheel::AuxWorkTimer;
use arinsal_thr_progress::InitOnceStatic;
use arinsal_thr_progress::erts_cache_aligned;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

/// `ERTS_SSI_AUX_WORK_SET_TMO` from erl_process.h.
pub const ERTS_SSI_AUX_WORK_SET_TMO: u32 = 1 << 12;
/// `ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK` from erl_process.h.
pub const ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK: u32 = 1 << 13;

/// `aux_work_tmo`: the shared timer that sets periodic aux work on threads that asked for it.
// Port of erts/emulator/beam/erl_process.c (ErtsAuxWorkTmo), OTP-29.1.1.
pub struct ErtsAuxWorkTmo {
    /// `aux_work_tmo->timer`, armed on scheduler 1's wheel.
    pub timer: AuxWorkTimer,
    /// `aux_work_tmo->initialized`: scheduler 1 has created its wheel.
    pub initialized: AtomicBool,
    /// `aux_work_tmo->refc`.
    pub refc: AtomicI32,
    /// `aux_work_tmo->type[]`: requested aux-work flags per aux-work thread.
    pub types: Box<[AtomicU32]>,
}

erts_cache_aligned! {
    static AUX_WORK_TMO: InitOnceStatic<ErtsAuxWorkTmo> = InitOnceStatic::new();
}

/// `aux_work_timeout_early_init`: the timeout storage, set up before the emulator allocators
/// start. erl_process.c's `erts_early_init_scheduling` calls it first.
// Port of erts/emulator/beam/erl_process.c:2811 (aux_work_timeout_early_init), OTP-29.1.1.
pub fn aux_work_timeout_early_init(max_no_aux_work_threads: usize) {
    AUX_WORK_TMO.init(ErtsAuxWorkTmo {
        timer: AuxWorkTimer::new(),
        initialized: AtomicBool::new(false),
        refc: AtomicI32::new(0),
        types: (0..max_no_aux_work_threads)
            .map(|_| AtomicU32::new(0))
            .collect(),
    });
}

/// `aux_work_tmo` after `aux_work_timeout_early_init`.
pub fn aux_work_tmo() -> &'static ErtsAuxWorkTmo {
    AUX_WORK_TMO.get()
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
            crate::raw::emulator::erts_setup_aux_work_timer();
        }
    }
    old
}
