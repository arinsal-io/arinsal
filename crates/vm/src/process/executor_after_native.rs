use super::*;

/// What the exit of a native call asks of the entry loop.
// Port of erts/emulator/beam/jit/arm/process_main.cpp (the labels `process_main` jumps to
// after a native call returns to the scheduler), OTP-29.1.1.
// The arms are the entry loop's own, moved as they were; their exits are explicit returns.
#[allow(clippy::needless_return)]
pub(super) fn context_switch(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    reg: &mut SchedulerRegisters,
    outcome: arinsal_beamasm::ExitReason,
) -> Result<Flow, VmError> {
    match outcome {
        arinsal_beamasm::ExitReason::Yield => {
            #[cfg(target_arch = "aarch64")]
            crate::beamasm_integration::count_native_yield();
            return Ok(Flow::Break(do_schedule_outcome(ctx)));
        }
        arinsal_beamasm::ExitReason::Returned => {
            if !resume_after_native_return(process) {
                return Ok(Flow::Break(Ok(RunState::Done(reg.x_reg_array[0]))));
            }
            return Ok(Flow::Continue);
        }
        arinsal_beamasm::ExitReason::Unsupported => {
            return Err(VmError::Unsupported("native execution unavailable".into()));
        }
    }
}
