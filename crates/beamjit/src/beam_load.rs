//! Port of `load_code` of erts/emulator/beam/beam_load.c (OTP-29.1.1): the loop that reads the
//! generic instructions, runs the transformation engine on the window at the head of the chain,
//! selects the specific instruction and hands it directly to `beam_load_emit_op` of the JIT
//! (jit/asm_load.c), which emits it into `stp->ba`.

use arinsal_beamasm::common::args::ArgVal;
use arinsal_beamops::{BeamOpArg, LoadCode, LoadCodeError, LoaderState, ReadStep, TeResult};

/// `load_code(stp)`: the code of the module of `stp` (read from `input` by `beamfile_read`,
/// prepared by `beam_load_prepare_emit`) emitted into `stp->ba`, one specific instruction at a
/// time as the transformation engine produces them.
// Port of erts/emulator/beam/beam_load.c:417-680 (load_code), OTP-29.1.1.
pub fn load_code(stp: &mut LoaderState, input: &[u8]) -> Result<(), LoadCodeError> {
    load_code_with(stp, input, &mut Load)
}

/// Beyond erts: what the optimizing tier's replay of `load_code` does with the module's code.
/// The replay emits only the functions it compiles; the others are loaded without emission
/// (the transformation engine still runs, so the file's dynamic literals and the loader state
/// stay as in the load) or only read.
pub trait Replay {
    /// A generic instruction the code reader produced (its opcode and operands).
    fn read(&mut self, stp: &LoaderState, opcode: i32, args: &[BeamOpArg]) -> ReadStep;
    /// Whether the selected instruction `specific` is emitted; before `true` the replay may
    /// position `stp` and `stp->ba` at the instruction's function.
    fn emit(&mut self, stp: &mut LoaderState, specific: u16) -> bool;
    /// An emitted instruction, with the operands as `beam_load_emit_op` massaged them, after
    /// its code is in `stp->ba`. `false` frees the rest of the chain: nothing after it is
    /// emitted.
    fn record(&mut self, stp: &LoaderState, specific: u16, args: &[ArgVal]) -> bool;
}

/// `load_code(stp)` replayed over a module's retained inputs for the optimizing tier: the same
/// loop and emitter, with `replay` deciding per instruction (see [`Replay`]).
// Port of erts/emulator/beam/beam_load.c:417-680 (load_code), OTP-29.1.1.
pub fn replay_code(
    stp: &mut LoaderState,
    input: &[u8],
    replay: &mut impl Replay,
) -> Result<(), LoadCodeError> {
    load_code_with(stp, input, &mut Replaying(replay))
}

/// The steps of the `load_code` loop that differ between a load and a replay.
trait LoadSteps {
    fn read(&mut self, stp: &LoaderState, opcode: i32, args: &[BeamOpArg]) -> ReadStep;
    /// Emits the selected instruction; `false` frees the rest of the chain.
    fn emit(&mut self, stp: &mut LoaderState) -> Result<bool, LoadCodeError>;
}

/// A module load: every instruction is loaded and emitted.
struct Load;

impl LoadSteps for Load {
    #[inline(always)]
    fn read(&mut self, _: &LoaderState, _: i32, _: &[BeamOpArg]) -> ReadStep {
        ReadStep::Load
    }

    #[inline(always)]
    fn emit(&mut self, stp: &mut LoaderState) -> Result<bool, LoadCodeError> {
        beam_load_emit_genop(stp).map(|()| true)
    }
}

struct Replaying<'r, R>(&'r mut R);

impl<R: Replay> LoadSteps for Replaying<'_, R> {
    #[inline(always)]
    fn read(&mut self, stp: &LoaderState, opcode: i32, args: &[BeamOpArg]) -> ReadStep {
        self.0.read(stp, opcode, args)
    }

    #[inline(always)]
    fn emit(&mut self, stp: &mut LoaderState) -> Result<bool, LoadCodeError> {
        // Read before the emit: `int_code_end` ends the code by setting `specific_op` to -1.
        let specific = stp.specific_op as u16;
        if !self.0.emit(stp, specific) {
            return Ok(true);
        }
        crate::raw::with_genop(stp, |op, operands, stp| {
            let args = beam_load_emit_op(stp, op, operands)?;
            Ok(self.0.record(stp, specific, args))
        })
    }
}

// Port of erts/emulator/beam/beam_load.c:417-680 (load_code), OTP-29.1.1.
#[inline]
fn load_code_with(
    stp: &mut LoaderState,
    input: &[u8],
    steps: &mut impl LoadSteps,
) -> Result<(), LoadCodeError> {
    let mut lc = LoadCode::new(stp, input);
    let result = (|| -> Result<(), LoadCodeError> {
        'get_next_instr: loop {
            match lc.get_next_instr_with(stp, |stp, opcode, args| steps.read(stp, opcode, args))? {
                ReadStep::Load => {}
                ReadStep::Drop => continue 'get_next_instr,
                ReadStep::End => {
                    lc.drop_chain(stp);
                    return Ok(());
                }
            }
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
                stp.select_specific()?;

                if !steps.emit(stp)? {
                    lc.drop_chain(stp);
                    continue 'get_next_instr;
                }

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
    // Beyond erts (docs/runtime/maps-in-place-update.md): every function is analysed, so each
    // entry site whose hand-offs all enter linear loops of the module is a threading site.
    if result.is_ok()
        && let Some(ba) = crate::raw::beamasm_ba_mut(stp)
    {
        ba.confirm_entry_sites(|entry| lc.linear().entry_site(entry));
    }
    stp.beamopallocator_dtor();
    result
}

/// `beam_load_emit_op(stp, tmp_op)` with `tmp_op = stp->genop`, the instruction `load_code`
/// selected `stp->specific_op` for: its operands are massaged in place and emitted into
/// `stp->ba`.
// Port of erts/emulator/beam/beam_load.c:648-650 (load_code), OTP-29.1.1.
#[inline]
fn beam_load_emit_genop(stp: &mut LoaderState) -> Result<(), LoadCodeError> {
    crate::raw::with_genop(stp, |op, operands, stp| {
        beam_load_emit_op(stp, op, operands).map(|_| ())
    })
}

/// `beam_load_emit_op`, returning the operands as the massage left them.
// Port of erts/emulator/beam/jit/asm_load.c:357-772 (beam_load_emit_op), OTP-29.1.1.
#[inline(always)]
fn beam_load_emit_op<'a>(
    stp: &mut LoaderState,
    _op: u16,
    operands: &'a mut [arinsal_beamops::BeamOpArg],
) -> Result<&'a [ArgVal], LoadCodeError> {
    #[cfg(target_arch = "x86_64")]
    return crate::x86::beam_load_emit_op(stp, operands);
    #[cfg(target_arch = "aarch64")]
    crate::arm::beam_load_emit_op(stp, _op, operands)
}
