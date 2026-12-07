//! The pieces of `load_code` of erts/emulator/beam/beam_load.c (OTP-29.1.1) that work on the
//! chain of generic instructions: the code reader with `last_op_next`, the transformation
//! engine on the window at the head of the chain, the selection of the specific instruction
//! and the deletion of the loaded one. The loop itself, which hands each instruction to
//! `beam_load_emit_op`, is in the JIT (`arinsal_beamjit::load_code`), next to the emit.

use crate::beam_op::*;
use crate::erts_tables::*;
use crate::loader_state::{LoaderState, erts_transform_engine};

pub use crate::loader_state::TeResult;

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

/// The locals of `load_code` that hold the chain: the code reader (`beamcodereader_new`) and
/// `last_op_next`. `Some(tail)` is the last operation of the chain, `None` with an empty chain
/// is `&stp->genop`; `tail_unknown` is C's NULL, found again by walking the chain.
// Port of erts/emulator/beam/beam_load.c:417-470 (load_code locals), OTP-29.1.1.
pub struct LoadCode<'a> {
    reader: BeamCodeReader<'a>,
    tail: Option<OpId>,
    tail_unknown: bool,
}

impl<'a> LoadCode<'a> {
    /// `beamcodereader_new(&stp->beam, &stp->beam.code)`, `last_op_next = &stp->genop`.
    pub fn new(stp: &LoaderState, input: &'a [u8]) -> Self {
        Self {
            reader: BeamCodeReader::new(stp.beam.code.slice(input), &stp.beam),
            tail: None,
            tail_unknown: false,
        }
    }

    /// `get_next_instr:` the next generic instruction, put last in the chain, and
    /// `stp->specific_op = -1`.
    // Port of erts/emulator/beam/beam_load.c:470-490 (load_code), OTP-29.1.1.
    #[inline]
    pub fn get_next_instr(&mut self, st: &mut LoaderState) -> Result<(), LoadCodeError> {
        let last_op = self
            .reader
            .next(&mut st.beam, &mut st.ops)
            .map_err(|ReadError(message)| error(message))?;
        // Create a new generic operation and put it last in the chain.
        if self.tail_unknown {
            self.tail = None;
            let mut cursor = st.genop;
            while let Some(id) = cursor {
                self.tail = Some(id);
                cursor = st.ops.op(id).next;
            }
            self.tail_unknown = false;
        }
        st.ops.op_mut(last_op).next = None;
        match self.tail {
            Some(previous) => st.ops.op_mut(previous).next = Some(last_op),
            None => st.genop = Some(last_op),
        }
        self.tail = Some(last_op);
        st.specific_op = -1;
        Ok(())
    }

    /// `erts_transform_engine(stp)` on the window at the head of the chain. After `TE_OK` the
    /// tail is no longer valid (`last_op_next = NULL`), or the chain is empty
    /// (`last_op_next = &stp->genop`).
    // Port of erts/emulator/beam/beam_load.c:500-530 (load_code, do_transform), OTP-29.1.1.
    #[inline]
    pub fn erts_transform_engine(&mut self, st: &mut LoaderState, input: &[u8]) -> TeResult {
        let result = erts_transform_engine(st, input);
        if result == TeResult::Ok {
            if st.genop.is_none() {
                self.tail = None;
                self.tail_unknown = false;
            } else {
                self.tail_unknown = true;
            }
        }
        result
    }

    /// The generic instruction just loaded deleted: `stp->genop = tmp_op->next`,
    /// `beamopallocator_free_op(tmp_op)`. `false` when the chain is now empty
    /// (`last_op_next = &stp->genop`).
    // Port of erts/emulator/beam/beam_load.c:652-668 (load_code), OTP-29.1.1.
    #[inline]
    pub fn delete_genop(&mut self, st: &mut LoaderState) -> bool {
        let genop = st.genop.expect("the chain has an instruction");
        let next = st.ops.op(genop).next;
        st.ops.free_op(genop);
        st.genop = next;
        if next.is_some() {
            return true;
        }
        self.tail = None;
        self.tail_unknown = false;
        false
    }
}

impl LoaderState {
    /// `gen_opc[stp->genop->op].transform != -1`.
    #[inline]
    pub fn genop_transform(&self) -> bool {
        let genop = self.genop.expect("the chain has an instruction");
        GEN_OPC[self.ops.op(genop).op as usize].transform
    }

    /// `stp->genop->next == NULL`.
    #[inline]
    pub fn genop_is_last(&self) -> bool {
        let genop = self.genop.expect("the chain has an instruction");
        self.ops.op(genop).next.is_none()
    }

    /// `stp->genop == NULL`.
    #[inline]
    pub fn genop_is_empty(&self) -> bool {
        self.genop.is_none()
    }

    /// From the collected generic instruction, find the specific instruction:
    /// `stp->specific_op`.
    // Port of erts/emulator/beam/beam_load.c:532-648 (load_code), OTP-29.1.1.
    #[inline]
    pub fn select_specific(&mut self) -> Result<(), LoadCodeError> {
        let genop = self.genop.expect("the chain has an instruction");
        let o = self.ops.op(genop);
        self.specific_op = select_specific(o.op, o.args())? as i32;
        Ok(())
    }

    /// `beamopallocator_dtor(&stp->op_allocator)`: every generic instruction freed.
    // Port of erts/emulator/beam/beam_file.c:2083-2096 (beamopallocator_dtor), OTP-29.1.1.
    pub fn beamopallocator_dtor(&mut self) {
        self.ops.dtor();
    }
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
