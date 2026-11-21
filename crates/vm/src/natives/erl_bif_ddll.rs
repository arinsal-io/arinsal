//! The dynamic driver loading BIFs of `erl_bif_ddll.c`.
//!
//! Port of erts/emulator/beam/erl_bif_ddll.c, OTP-29.1.1. Each BIF is a direct
//! `bif_table[].f` body with `(c_p, reg, I)`; driver state and load/unload work
//! stay in the DDLL implementation module.

use arinsal_beamasm::ProcessHeader;

/// `erl_ddll:try_load/3`.
// Port of erts/emulator/beam/erl_bif_ddll.c:178 (erl_ddll_try_load_3), OTP-29.1.1.
pub(crate) extern "C" fn try_load_3(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    crate::natives::bif::bif_sched(c_p, reg, i, |_, process, ctx, [path, name, options]| {
        crate::ddll::try_load(process, ctx, &[path, name, options])
    })
}

/// `erl_ddll:try_unload/2`.
// Port of erts/emulator/beam/erl_bif_ddll.c:489 (erl_ddll_try_unload_2), OTP-29.1.1.
pub(crate) extern "C" fn try_unload_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    crate::natives::bif::bif_sched(c_p, reg, i, |_, process, ctx, [name, options]| {
        crate::ddll::try_unload(process, ctx, &[name, options])
    })
}

/// `erl_ddll:loaded_drivers/0`.
// Port of erts/emulator/beam/erl_bif_ddll.c:666 (erl_ddll_loaded_drivers_0), OTP-29.1.1.
pub(crate) extern "C" fn loaded_drivers_0(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    crate::natives::bif::bif_process(c_p, reg, i, |process, []| {
        crate::ddll::loaded_drivers(process)
    })
}

/// `erl_ddll:info/2`.
// Port of erts/emulator/beam/erl_bif_ddll.c:694 (erl_ddll_info_2), OTP-29.1.1.
pub(crate) extern "C" fn info_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    crate::natives::bif::bif_process(c_p, reg, i, |process, [name, item]| {
        crate::ddll::info(process, &[name, item])
    })
}

/// `erl_ddll:monitor/2`.
// Port of erts/emulator/beam/erl_bif_ddll.c:655 (erl_ddll_monitor_2), OTP-29.1.1.
pub(crate) extern "C" fn monitor_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    crate::natives::bif::bif_sched(c_p, reg, i, |_, process, ctx, [kind, description]| {
        crate::ddll::monitor(process, ctx, &[kind, description])
    })
}

/// `erl_ddll:demonitor/1`.
// Port of erts/emulator/beam/erl_bif_ddll.c:641 (erl_ddll_demonitor_1), OTP-29.1.1.
pub(crate) extern "C" fn demonitor_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    crate::natives::bif::bif_sched(c_p, reg, i, |_, _, ctx, [reference]| {
        crate::ddll::demonitor(ctx, reference)
    })
}

/// `erl_ddll:format_error_int/1`.
// Port of erts/emulator/beam/erl_bif_ddll.c:813 (erl_ddll_format_error_int_1), OTP-29.1.1.
pub(crate) extern "C" fn format_error_int_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    crate::natives::bif::bif_process(c_p, reg, i, |process, [code]| {
        crate::ddll::format_error(process, code)
    })
}
