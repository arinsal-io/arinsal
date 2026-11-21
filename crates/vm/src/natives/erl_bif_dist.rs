//! The distribution control data BIFs of dist.c.
//!
//! Port of erts/emulator/beam/dist.c, OTP-29.1.1. Each entry has the
//! `(c_p, reg, I)` ABI used by `bif_table[].f`.

use arinsal_beamasm::ProcessHeader;

/// `erlang:dist_ctrl_get_data/1` returns the next framed controller packet.
// Port of erts/emulator/beam/dist.c:4559-4653 (dist_ctrl_get_data_1), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_get_data_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched(c_p, reg, i, |_vm, process, ctx, [handle]| {
        crate::dist::get_data(process, ctx, handle)
    })
}

/// `erlang:dist_ctrl_put_data/2` decodes and delivers a packet from the controller.
// Port of erts/emulator/beam/dist.c:4333-4557 (dist_ctrl_put_data_2), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_put_data_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched(c_p, reg, i, |_vm, process, ctx, [handle, data]| {
        crate::dist::put_data(process, ctx, handle, data)
    })
}
