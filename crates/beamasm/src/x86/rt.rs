//! Runtime symbols used by generated x86-64 BeamAsm code.
//!
//! Port of erts/emulator/beam/jit/x86/beam_asm_global.cpp (runtime call sites),
//! OTP-29.1.1.

pub use super::raw::*;

/// `ErtsCodeIndex the_active_code_index` (code_ix.h): the node's active code index,
/// read by `emit_leave_runtime<eCodeIndex>`.
pub use arinsal_term::code_ix::the_active_code_index;

/// `Uint erts_system_monitor_long_schedule` (erl_process.h): read by the generated
/// `schedule_next` through its address.
pub use arinsal_erts_process::erts_system_monitor_long_schedule;

/// Code address of an erts runtime symbol for BeamAsm `runtime_call`.
///
/// The emitter embeds this address for generated code to call with the runtime ABI.
#[inline(always)]
pub fn addr(f: *const ()) -> usize {
    f as usize
}

/// Returns the initialized callback address embedded by `i_perf_counter`:
/// `erts_sys_time_data__.r.o.perf_counter` (`sys_hrtime` on Windows).
// Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_i_perf_counter), OTP-29.1.1.
pub fn perf_counter_address() -> usize {
    arinsal_erts_process::sys_time::perf_counter_callback() as usize
}

/// `patchCatches` (`beam_jit_common.cpp:506-531`): `beam_catches_cons(cp, cdr, NULL)`.
pub fn beam_catches_cons_nil(cp: usize, cdr: u32) -> u32 {
    beam_catches_cons(cp, cdr, core::ptr::null_mut())
}

#[cfg(windows)]
compile_error!("the x86-64 BeamAsm entry bridge implements the System V ABI only");
