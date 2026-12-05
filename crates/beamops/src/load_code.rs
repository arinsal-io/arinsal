//! Port of `load_code` of erts/emulator/beam/beam_load.c (OTP-29.1.1): the loop that reads the
//! generic instructions, runs the transformation engine on the window at the head of the chain,
//! selects the specific instruction, and hands the `BeamOp` operands directly to
//! `beam_load_emit_op` (`OpSink::emit`).

use crate::beam_op::*;
use crate::erts_tables::*;
use crate::loader_state::{LoaderState, TeResult, erts_transform_engine};
use crate::{OpSink, TransformArena};

/// Why a module cannot be loaded: the `BeamLoadError*` messages of `load_code`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadCodeError(pub String);

impl std::fmt::Display for LoadCodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LoadCodeError {}

#[cold]
#[inline(never)]
fn error(message: impl Into<String>) -> LoadCodeError {
    LoadCodeError(message.into())
}

/// `load_code`: transforms the module's code and hands its specific instructions to `sink`.
// Port of erts/emulator/beam/beam_load.c:417-680 (load_code), OTP-29.1.1.
pub(crate) fn load_code<S: OpSink>(
    st: &mut LoaderState<'_>,
    arena: &mut TransformArena,
    sink: &mut S,
) -> Result<(), LoadCodeError> {
    let beam = st.beam;
    // Port of erts/emulator/beam/beam_load.c:erts_prepare_loading (the `max_opcode` checks),
    // OTP-29.1.1.
    if beam.code.max_opcode as usize > MAX_GENERIC_OPCODE {
        return Err(error(format!(
            "This BEAM file was compiled for a later version of the runtime system than the \
             current (Erlang/OTP 29).\n  To fix this, please recompile this module with an OTP \
             29 compiler.\n  (Use of opcode {}; this emulator supports only up to {}.)",
            beam.code.max_opcode, MAX_GENERIC_OPCODE
        )));
    } else if (beam.code.max_opcode as i32) < GENOP_SWAP_2 {
        return Err(error(
            "This BEAM file was compiled for an old version of the runtime system.\n  To fix \
             this, please re-compile this module with Erlang/OTP 25 or later.\n",
        ));
    }
    st.ops = std::mem::take(&mut arena.beam_ops);
    let result = run(st, sink);
    arena.beam_ops = std::mem::take(&mut st.ops);
    result
}

fn run<S: OpSink>(st: &mut LoaderState, sink: &mut S) -> Result<(), LoadCodeError> {
    let mut reader = BeamCodeReader::new(st.beam);
    // `last_op_next`: `Some(tail)` is the last operation of the chain, `None` with an empty chain
    // is `&stp->genop`; `tail_unknown` is C's NULL, found again by walking the chain.
    let mut tail: Option<OpId> = None;
    let mut tail_unknown = false;
    'get_next_instr: loop {
        let last_op = reader
            .next(&st.atoms, &mut st.ops, &mut st.literals)
            .map_err(|ReadError(message)| error(message))?;

        // Create a new generic operation and put it last in the chain.
        if tail_unknown {
            tail = None;
            let mut cursor = st.genop;
            while let Some(id) = cursor {
                tail = Some(id);
                cursor = st.ops.op(id).next;
            }
            tail_unknown = false;
        }
        st.ops.op_mut(last_op).next = None;
        match tail {
            Some(previous) => st.ops.op_mut(previous).next = Some(last_op),
            None => st.genop = Some(last_op),
        }
        tail = Some(last_op);

        'do_transform: loop {
            let genop = st.genop.expect("the chain has an instruction");
            let generic = st.ops.op(genop).op as usize;
            if GEN_OPC[generic].transform {
                if st.ops.op(genop).next.is_none() {
                    // Simple heuristic: most transformations require at least two
                    // instructions, so make sure that there are. That reduces the number of
                    // TE_SHORT_WINDOWs.
                    continue 'get_next_instr;
                }
                match erts_transform_engine(st) {
                    // No transformation found: load the instruction.
                    TeResult::Fail => {}
                    TeResult::Ok => {
                        // Some transformation was applied. The tail is no longer valid and the
                        // chain may be empty. Try to transform again.
                        if st.genop.is_none() {
                            tail = None;
                            tail_unknown = false;
                            continue 'get_next_instr;
                        }
                        tail_unknown = true;
                        continue 'do_transform;
                    }
                    // Fetch a new instruction before trying the transformation again.
                    TeResult::ShortWindow => continue 'get_next_instr,
                }
            }

            // From the collected generic instruction, find the specific instruction and pass its
            // `BeamOp` arguments straight to `beam_load_emit_op` (`OpSink::emit`).
            let genop = st.genop.expect("the chain has an instruction");
            let ops = std::mem::take(&mut st.ops);
            let o = ops.op(genop);
            let op = o.op;
            let args = o.args();
            let specific = match select_specific(op, args) {
                Ok(specific) => specific,
                Err(err) => {
                    st.ops = ops;
                    return Err(err);
                }
            };
            let is_end = op == GENOP_INT_CODE_END_0;
            let emit_result = sink.emit(st, op as u16, specific as u16, args);
            st.ops = ops;
            if let Err(err) = emit_result {
                return Err(error(err));
            }

            if !is_end {
                // Delete the generic instruction just loaded.
                let next = st.ops.op(genop).next;
                st.ops.free_op(genop);
                st.genop = next;
                if next.is_some() {
                    continue 'do_transform;
                }
                tail = None;
                tail_unknown = false;
                continue 'get_next_instr;
            }
            // End of code found.
            break 'get_next_instr;
        }
    }
    Ok(())
}

/// The selection of the specific instruction in `load_code` (the BeamAsm variant: the first
/// specific instruction whose operand masks accept the operands). Returns its index in `OPC`.
// Port of erts/emulator/beam/beam_load.c:498-648 (load_code, specific selection), OTP-29.1.1.
#[inline(always)]
fn select_specific(op: i32, args: &[BeamOpArg]) -> Result<usize, LoadCodeError> {
    let entry = &GEN_OPC[op as usize];
    let num_specific = entry.num_specific;
    if num_specific == 1 {
        // There is only one possible specific instruction. Note that the operands for the
        // instruction will be verified in `beam_load_emit_op`.
        return Ok(entry.specific as usize);
    }
    select_specific_multi(op, entry, args)
}

fn select_specific_multi(
    op: i32,
    entry: &GenOpEntry,
    args: &[BeamOpArg],
) -> Result<usize, LoadCodeError> {
    let num_specific = entry.num_specific;
    if num_specific != 0 {
        // Use bit masks to quickly find the most specific of the possible specific instructions
        // associated with this generic instruction.
        let mut mask = [0u32; 3];
        let arity = entry.arity;
        debug_assert!(2 * mask.len() >= arity);
        for (arg, a) in args[..arity].iter().enumerate() {
            mask[arg / 2] |= (1u32 << a.ty) << ((arg % 2) << 4);
        }
        let start = entry.specific as usize;
        for (offset, opc_entry) in OPC[start..start + num_specific].iter().enumerate() {
            let m = &opc_entry.mask;
            if (m[0] & mask[0]) == mask[0]
                && (m[1] & mask[1]) == mask[1]
                && (m[2] & mask[2]) == mask[2]
            {
                return Ok(start + offset);
            }
        }
    }
    select_specific_error(op, entry, args)
}

#[cold]
#[inline(never)]
fn select_specific_error(
    op: i32,
    entry: &GenOpEntry,
    args: &[BeamOpArg],
) -> Result<usize, LoadCodeError> {
    // No specific instruction found. No specific instructions and no transformations means that
    // the instruction is obsolete.
    if entry.num_specific == 0 && !entry.transform {
        return Err(error(
            "please recompile this module with an OTP 29 compiler",
        ));
    }
    // Some generic instructions have a special error message.
    match op {
        GENOP_UNSUPPORTED_GUARD_BIF_3 => {
            let text = |index: usize| {
                arinsal_term::global_atoms()
                    .text(arinsal_term::Atom(args[index].val as u32))
                    .unwrap_or("?")
                    .to_owned()
            };
            Err(error(format!(
                "unsupported guard BIF: {}:{}/{}\n",
                text(0),
                text(1),
                args[2].val
            )))
        }
        GENOP_BAD_BS_MATCH_1 => {
            let sub_command = args[0];
            if sub_command.ty == TAG_A {
                Err(error(format!(
                    "bs_match: invalid sub instruction '{}' (is this BEAM file generated by a future version of Erlang/OTP?)\n",
                    arinsal_term::global_atoms()
                        .text(arinsal_term::Atom(sub_command.val as u32))
                        .unwrap_or("?")
                )))
            } else {
                Err(error("bs_match: invalid operands (corrupt BEAM file?)\n"))
            }
        }
        _ => Err(error("no specific operation found")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_specific_handles_zero_specific_ops_without_panicking() {
        let err = select_specific(GENOP_BAD_BS_MATCH_1, &[BeamOpArg::new(TAG_U, 0)])
            .expect_err("bad_bs_match has no specific op");
        assert!(err.0.contains("bs_match: invalid operands"), "{err}");
    }
}
