//! Port of `load_code` of erts/emulator/beam/beam_load.c (OTP-29.1.1): the loop that reads the
//! generic instructions, runs the transformation engine on the window at the head of the chain,
//! selects the specific instruction and hands it directly to `beam_load_emit_op` of the JIT
//! (jit/asm_load.c), which emits it into `stp->ba`.

use crate::beam_asm::CompileError;
#[cfg(target_arch = "aarch64")]
use arinsal_beamasm::beam_asm_global::BeamGlobalAssembler;
use arinsal_beamasm::common::args::ArgVal;
use arinsal_beamops::{LoadCode, LoadCodeError, LoaderState, TeResult};

/// `load_code(stp)`: the code of the module of `stp` (read from `input` by `beamfile_read`,
/// prepared by `beam_load_prepare_emit`) emitted into `stp->ba`, one specific instruction at a
/// time as the transformation engine produces them.
// Port of erts/emulator/beam/beam_load.c:417-680 (load_code), OTP-29.1.1.
pub fn load_code(
    stp: &mut LoaderState,
    input: &[u8],
    #[cfg(target_arch = "aarch64")] ga: &BeamGlobalAssembler,
) -> Result<(), CompileError> {
    let module = stp.module_atom();
    // The operand vector `beamasm_emit` converts each instruction's operands into.
    let mut args: Vec<ArgVal> = Vec::with_capacity(16);
    #[cfg(target_arch = "aarch64")]
    let strings = stp.strings(input);
    let mut lc = LoadCode::new(stp, input);
    let result = (|| -> Result<(), String> {
        'get_next_instr: loop {
            lc.get_next_instr(stp)
                .map_err(|LoadCodeError(error)| error)?;
            'do_transform: loop {
                if stp.genop_transform() {
                    if stp.genop_is_last() {
                        // Simple heuristic: most transformations require at least two
                        // instructions, so make sure that there are. That reduces the number
                        // of TE_SHORT_WINDOWs.
                        continue 'get_next_instr;
                    }
                    match lc.erts_transform_engine(stp, input) {
                        // No transformation found: load the instruction.
                        TeResult::Fail => {}
                        // Some transformation was applied: try to transform again, or fetch
                        // the next instruction when the chain is empty.
                        TeResult::Ok if stp.genop_is_empty() => continue 'get_next_instr,
                        TeResult::Ok => continue 'do_transform,
                        // Fetch a new instruction before trying the transformation again.
                        TeResult::ShortWindow => continue 'get_next_instr,
                    }
                }

                // From the collected generic instruction, find the specific instruction.
                stp.select_specific()
                    .map_err(|LoadCodeError(error)| error)?;

                beam_load_emit_genop(
                    stp,
                    &mut args,
                    #[cfg(target_arch = "aarch64")]
                    ga,
                    #[cfg(target_arch = "aarch64")]
                    strings,
                )?;

                if stp.specific_op != -1 {
                    // Delete the generic instruction just loaded.
                    if lc.delete_genop(stp) {
                        continue 'do_transform;
                    }
                    continue 'get_next_instr;
                }
                // End of code found.
                return Ok(());
            }
        }
    })();
    stp.beamopallocator_dtor();
    result.map_err(|error| {
        let name = arinsal_term::global_atoms()
            .text(module)
            .unwrap_or_default();
        CompileError::Assemble(format!("{name}: {error}"))
    })
}

/// `beam_load_emit_op(stp, tmp_op)` with `tmp_op = stp->genop`, the instruction `load_code`
/// selected `stp->specific_op` for: emitted into `stp->ba`. `args` is the operand vector
/// `beamasm_emit` converts the operands into, reused across one load; on arm, `ga` is the
/// global assembler and `strings` is `stp->beam.strings` in the bytes the module was read from.
// Port of erts/emulator/beam/beam_load.c:648-650 (load_code) and jit/asm_load.c:357-772
// (beam_load_emit_op), OTP-29.1.1.
#[inline]
pub fn beam_load_emit_genop(
    stp: &mut LoaderState,
    args: &mut Vec<ArgVal>,
    #[cfg(target_arch = "aarch64")] ga: &BeamGlobalAssembler,
    #[cfg(target_arch = "aarch64")] strings: &[u8],
) -> Result<(), String> {
    #[cfg(target_arch = "x86_64")]
    return crate::raw::with_genop(stp, |op, operands, stp| {
        crate::x86::beam_load_emit_op(stp, op, operands, args)
    });
    #[cfg(target_arch = "aarch64")]
    return crate::raw::with_genop(stp, |op, operands, stp| {
        crate::arm::beam_load_emit_op(stp, op, operands, args, ga, strings)
    });
}
