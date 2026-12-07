//! The BeamAsm loader's instruction pipeline: the generic instructions of a BEAM file go through
//! the transformation engine and the specific-instruction selection of erts, a port of
//! beam_load.c, beam_file.c and the code `beam_makeops` generates. The `load_code` loop that
//! hands each specific instruction to `beam_load_emit_op` is in `arinsal_beamjit`.

#![deny(unsafe_code)]
#[cfg(test)]
use arinsal_term_test_symbols as _;

mod beam_file;
mod beam_op;
pub mod disasm;
pub use beam_file::{
    BeamFileReadError, ERTS_JIT_ASM_DUMP, IffFile, beamfile_read, iff_init, iff_read_chunk,
};
pub use beam_op::{
    BeamOpArg, MAX_REG, REG_TYPE_SHIFT, TAG_A, TAG_F, TAG_H, TAG_I, TAG_L, TAG_N, TAG_O, TAG_P,
    TAG_Q, TAG_R, TAG_TO_LETTER, TAG_U, TAG_V, TAG_X, TAG_Y, TAG_Z,
};
#[doc(hidden)]
pub mod erts_tables;
pub use erts_tables::beam_opcodes;
mod load_code;
mod loader_state;
pub use load_code::{LoadCode, LoadCodeError, TeResult};
pub use loader_state::{
    BifImport, ERTS_DEBUGGER_ENABLED, ERTS_DEBUGGER_LINE_BREAKPOINTS, LineInstr, LoaderState,
    beam_load_purge_aux,
};
mod beam_code;
pub use beam_code::{BeamCodeHeader, BeamDebugItem, BeamDebugTab, CoverageMode};
mod transform_helpers;

#[cfg(test)]
mod transform_helpers_tests;

#[cfg(test)]
pub(crate) fn init_test_runtime() {
    arinsal_difftest::start_test_allocators();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    arinsal_beam::beamfile_init();
}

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

// `OPC_GENERICS_ARM`, `OPC_GENERICS_X86`.
include!(concat!(env!("OUT_DIR"), "/opc_generics.rs"));

/// The `opc[]` of the JIT architecture `jit` (`"arm"` or `"x86"`, erts' `JIT_ARCH`) as
/// `(generic name, generic number)` per specific instruction, whatever architecture this crate
/// was built for: a build script runs on the host but generates code for the target.
pub fn opc_generics(jit: &str) -> Option<&'static [(&'static str, u16)]> {
    match jit {
        "arm" => Some(OPC_GENERICS_ARM),
        "x86" => Some(OPC_GENERICS_X86),
        _ => None,
    }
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

impl LoaderState {
    /// `beamfile_read` and `beam_load_prepare_emit` of a module inspected outside a node: the
    /// BIF imports are the `bif.tab` identities, without entry points.
    // Port of erts/emulator/beam/jit/asm_load.c:47-195 (beam_load_prepare_emit), OTP-29.1.1.
    pub fn read_outside_node(
        input: &[u8],
        instrument_line_breakpoints: bool,
    ) -> Result<Self, LoadCodeError> {
        let mut stp = LoaderState::new();
        beamfile_read(input, &mut stp.beam).map_err(|error| LoadCodeError(format!("{error:?}")))?;
        stp.prepare_code_tables(instrument_line_breakpoints, CoverageMode::None)?;
        let atoms = arinsal_term::global_atoms();
        for i in 0..stp.beam.imports.count() {
            let import = &stp.beam.imports.entries()[i];
            let bif = (|| {
                let module = atoms.text(import.module.as_atom()?)?;
                let function = atoms.text(import.function.as_atom()?)?;
                let arity = u8::try_from(import.arity).ok()?;
                arinsal_spec::bif_lookup(module, function, arity)
            })();
            if let Some(bif) = bif {
                stp.set_bif_import(
                    i,
                    BifImport {
                        number: bif.index,
                        function: None,
                    },
                );
            }
        }
        Ok(stp)
    }
}

/// The compiled transformation programs as text (see `tests/erts_programs.rs`).
#[doc(hidden)]
pub fn erts_programs_dump() -> &'static str {
    include_str!(concat!(env!("OUT_DIR"), "/erts_programs.txt"))
}

/// The text of a global atom, as a `TAG_A` [`BeamOpArg`] names one.
pub fn atom_name(index: u32) -> Option<&'static str> {
    arinsal_term::global_atoms().text(arinsal_term::Atom(index))
}

/// The global atom index of `name`, creating the atom when needed.
pub fn global_atom_index(name: &str) -> Option<u32> {
    arinsal_term::global_atoms()
        .intern(name)
        .ok()
        .map(|atom| atom.0)
}
