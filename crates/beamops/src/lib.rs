//! The BeamAsm loader's instruction pipeline: the generic instructions of a BEAM file go through
//! the transformation engine and the specific-instruction selection of erts, a port of
//! beam_load.c, beam_file.c and the code `beam_makeops` generates. The `load_code` loop that
//! hands each specific instruction to `beam_load_emit_op` is in `arinsal_beamjit`.

#![deny(unsafe_code)]
// The erts functions the unit-tested code reaches are the VM's.
#[cfg(test)]
use arinsal_vm as _;

mod beam_file;
mod beam_op;
#[cfg(any(test, feature = "test-support"))]
pub mod disasm;
pub use beam_file::{
    BeamFileChunks, BeamFileReadError, ERTS_JIT_ASM_DUMP, ERTS_NO_LINE_INFO, IffFile,
    beamfile_read, iff_init, iff_read_chunk,
};
pub use beam_file::{BeamReplaySource, ModuleLiteral, beamfile_read_tier2, capture_tier2_source};
pub use beam_op::{
    BeamOpArg, MAX_REG, REG_TYPE_SHIFT, TAG_A, TAG_F, TAG_H, TAG_I, TAG_L, TAG_N, TAG_O, TAG_P,
    TAG_Q, TAG_R, TAG_TO_LETTER, TAG_U, TAG_V, TAG_X, TAG_Y, TAG_Z,
};
#[doc(hidden)]
pub mod erts_tables;
pub use erts_tables::beam_opcodes;
mod inet_send;
mod load_code;
mod loader_state;
mod map_ownership;
pub use load_code::{LoadCode, LoadCodeError, PLEASE_RECOMPILE, ReadStep, TeResult};
pub use loader_state::{
    BifTable, ERTS_DEBUGGER_ENABLED, ERTS_DEBUGGER_LINE_BREAKPOINTS, ErtsActiveExportEntryFn,
    ErtsSendErrorToLoggerFn, LineInstr, LoaderState, beam_load_purge_aux, bif_id, bif_table,
    erts_active_export_entry,
};
pub use map_ownership::LinearModule;
mod beam_code;
pub use beam_code::{BeamCodeHeader, BeamDebugItem, BeamDebugTab, CoverageMode};
mod transform_helpers;

/// The loader's `is_exit_bif` predicate on import `index` of `st`: a BIF that always raises,
/// whose `call_ext_only`/`call_ext_last` the loader turns into a `call_light_bif` with no
/// `deallocate; return` after it.
pub fn is_exit_bif_import(st: &mut LoaderState, index: usize) -> bool {
    transform_helpers::predicates::is_exit_bif(
        st,
        BeamOpArg {
            ty: beam_op::TAG_U,
            val: index as u64,
        },
    )
}

#[cfg(test)]
mod transform_helpers_tests;

/// The opcode tables of the erts build, as text (for comparison with a real erts's tables).
#[doc(hidden)]
pub fn erts_tables_dump() -> String {
    erts_tables::dump()
}

/// The generated opcode-table entry selected by the loader for one generic operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpecificOpInfo {
    /// The generic operation number in `gen_opc[]`.
    pub generic_op: u16,
    /// The generic operation name.
    pub generic_name: &'static str,
    /// The specific operation's generated name in `opc[]`.
    pub name: &'static str,
    /// The specific operation's operand signature.
    pub sign: &'static str,
}

/// Returns the number of specific operation entries in OTP's generated `opc[]` table.
pub fn specific_op_count() -> usize {
    erts_tables::NUM_SPECIFIC_OPS
}

/// `opc[specific]` of OTP's generated table: the operation's print name and operand signature,
/// by direct index as `beam_load_emit_op` reads `opc[tmp_op->op].sign`.
pub fn specific_op(specific: u16) -> Option<(&'static str, &'static str)> {
    let op = erts_tables::OPC.get(usize::from(specific))?;
    Some((op.name, op.sign))
}

/// Returns details for one specific operation in OTP's generated `opc[]` table, with the
/// generic operation it belongs to (a scan of `gen_opc[]`, for tools; the loader indexes
/// `opc[]` with `specific_op`).
pub fn specific_op_info(specific: u16) -> Option<SpecificOpInfo> {
    let (name, sign) = specific_op(specific)?;
    let specific = usize::from(specific);
    let (generic_op, generic) = erts_tables::GEN_OPC
        .iter()
        .enumerate()
        .find(|(_, generic)| {
            generic.specific >= 0
                && specific >= generic.specific as usize
                && specific < generic.specific as usize + generic.num_specific
        })?;
    Some(SpecificOpInfo {
        generic_op: u16::try_from(generic_op).ok()?,
        generic_name: generic.name,
        name,
        sign,
    })
}

/// The name of a generic operation, which is the name of its specific operation.
pub fn generic_op_name(op: u16) -> &'static str {
    erts_tables::GEN_OPC[usize::from(op)].name
}

/// The number of generic operations (the length of the table `generic_op_name` indexes).
pub const NUM_GENERIC_OPS: usize = erts_tables::NUM_GENERIC_OPS;

/// `MAX_GENERIC_OPCODE`: the highest generic opcode a BEAM file may use.
pub const MAX_GENERIC_OPCODE: usize = erts_tables::MAX_GENERIC_OPCODE;

include!(concat!(env!("OUT_DIR"), "/specific_ops.rs"));

// `beamasm_emit!` and `BEAMASM_PROTOS`: the BeamAsm dispatch glue of the target JIT.
include!(concat!(env!("OUT_DIR"), "/beamasm_emit.rs"));

/// The compiled transformation programs as text (see `tests/erts_programs.rs`).
#[doc(hidden)]
pub fn erts_programs_dump() -> &'static str {
    include_str!(concat!(env!("OUT_DIR"), "/erts_programs.txt"))
}

/// The text of a global atom, as a `TAG_A` [`BeamOpArg`] names one.
pub fn atom_name(index: u32) -> &'static str {
    arinsal_term::global_atoms().text(arinsal_term::Atom(index))
}

/// The global atom index of `name`, creating the atom when needed.
pub fn global_atom_index(name: &str) -> Option<u32> {
    arinsal_term::global_atoms()
        .intern(name)
        .ok()
        .map(|atom| atom.0)
}
