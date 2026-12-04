//! The BeamAsm loader's instruction pipeline: the generic instructions of a BEAM file go through
//! the transformation engine and the specific-instruction selection of erts (`load_code`), a
//! port of beam_load.c, beam_file.c and the code `beam_makeops` generates, and come out one by
//! one as the specific operations the module assembler emits (`beam_load_emit_op` handing each
//! to `beamasm_emit`).

#![forbid(unsafe_code)]
#[cfg(test)]
use arinsal_term_test_symbols as _;

mod beam_file;
mod beam_op;
pub use beam_file::{BeamFileLiterals, file_atoms};
#[doc(hidden)]
pub mod erts_tables;
pub use erts_tables::beam_opcodes;
mod load_code;
mod loader_state;
pub use load_code::LoadCodeError;
pub use loader_state::{BifImport, LoaderState};
mod transform_helpers;

#[cfg(test)]
mod transform_helpers_tests;
use arinsal_beam::BeamFile;

/// The opcode tables of the erts build, as text (for comparison with a real erts's tables).
#[doc(hidden)]
pub fn erts_tables_dump() -> String {
    erts_tables::dump()
}

/// An operand of a specific operation: what `beam_load_emit_op` leaves in the operand array
/// that `beamasm_emit` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecificOperand {
    /// X register index.
    X(u32),
    /// Y stack slot index.
    Y(u32),
    /// Float register index.
    FloatRegister(u32),
    /// Label index.
    Label(u32),
    /// Global atom index, as erts atoms are (the atom table of the node, not of the module).
    Atom(u32),
    /// Export-table entry index.
    Export(u32),
    /// Literal table index, complemented for an entry in the dynamic table.
    Literal(i64),
    /// Small signed immediate.
    SmallInt(i64),
    /// Unsigned immediate.
    Unsigned(u64),
    /// A tuple arity header (`make_arityval(Arity)`): `TAG_v` of `select_tuple_arity`, which
    /// asm_load.c passes to the assembler as an `'I'` immediate with the header word as is.
    ArityVal(u64),
    /// Nil operand.
    Nil,
    /// An X register with the compiler's `Type` chunk entry (`{tr, Reg, Type}`); only produced
    /// by the typed transform, for operations that use operand types.
    TypedX {
        /// The register index.
        index: u32,
        /// Index into the module's `Type` chunk.
        type_index: u32,
    },
    /// A Y register with the compiler's `Type` chunk entry.
    TypedY {
        /// The register index.
        index: u32,
        /// Index into the module's `Type` chunk.
        type_index: u32,
    },
}

/// What the loader hands the module assembler: the receiver of `beamasm_emit`.
pub trait OpSink {
    /// `beamasm_emit`: one selected specific operation and its generic operation number.
    fn emit(
        &mut self,
        state: &mut LoaderState<'_>,
        op: u16,
        specific: u16,
        operands: &[SpecificOperand],
    ) -> Result<(), String>;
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

/// A specific operation, owned: what a tool that collects the output of the loader gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpecificOp {
    op: u16,
    specific: u16,
    operands: Vec<SpecificOperand>,
}

impl SpecificOp {
    /// The generic operation number.
    pub fn id(&self) -> u16 {
        self.op
    }

    /// The selected OTP specific operation number.
    pub fn specific_id(&self) -> u16 {
        self.specific
    }

    /// The OTP operation name.
    pub fn name(&self) -> &'static str {
        generic_op_name(self.op)
    }

    /// The operands.
    pub fn operands(&self) -> &[SpecificOperand] {
        &self.operands
    }
}

/// Reusable storage of the loader: its operation allocator, kept between modules so freed
/// operations are reused by later modules.
#[derive(Default)]
pub struct TransformArena {
    /// The operation allocator of the loader (`op_allocator`).
    beam_ops: beam_op::BeamOpAllocator,
    /// The operand array of the operation being emitted.
    operands: Vec<SpecificOperand>,
}

impl TransformArena {
    /// Creates an empty reusable transformation arena.
    pub fn new() -> Self {
        Self::default()
    }
}

include!(concat!(env!("OUT_DIR"), "/specific_ops.rs"));

// `beamasm_emit!` and `BEAMASM_PROTOS`: the BeamAsm dispatch glue of the target JIT.
include!(concat!(env!("OUT_DIR"), "/beamasm_emit.rs"));

/// Loads the code of a module like `load_code` of erts: the operations go to `sink` one by one,
/// as the engine produces them.
// Port of erts/emulator/beam/beam_load.c:load_code, OTP-29.1.1.
pub fn load_code<S: OpSink>(
    beam: &BeamFile,
    instrument_line_breakpoints: bool,
    typed: bool,
    arena: &mut TransformArena,
    sink: &mut S,
) -> Result<(), LoadCodeError> {
    file_atoms(beam).map_err(|(index, error)| LoadCodeError(format!("atom {index}: {error:?}")))?;
    let literals = BeamFileLiterals::read(beam)
        .map_err(|index| LoadCodeError(format!("bad literal {index}")))?;
    let mut state = LoaderState::prepare_emit(
        beam,
        literals,
        declared_bif_imports(beam),
        instrument_line_breakpoints,
    )?;
    let module = state.atoms[0];
    state
        .literals
        .read_records(beam, module)
        .map_err(|error| LoadCodeError(format!("record definition: {error:?}")))?;
    load_prepared_code(&mut state, typed, arena, sink)
}

/// `load_code` after `beam_load_prepare_emit` has bound imports through the active code index.
pub fn load_prepared_code<S: OpSink>(
    state: &mut LoaderState<'_>,
    typed: bool,
    arena: &mut TransformArena,
    sink: &mut S,
) -> Result<(), LoadCodeError> {
    load_code::load_code(state, typed, arena, sink)
}

// The standalone opcode dump only needs BIF identities. Native loading passes the entries
// resolved in the node's active code index instead.
/// BIF identities for inspecting a module outside a running node.
pub fn declared_bif_imports(beam: &BeamFile) -> Vec<Option<BifImport>> {
    beam.imports
        .iter()
        .map(|import| {
            let module = beam.atom(import.module_atom)?;
            let function = beam.atom(import.function_atom)?;
            let arity = u8::try_from(import.arity).ok()?;
            let bif = arinsal_spec::bif_lookup(module, function, arity)?;
            Some(BifImport {
                number: bif.index,
                function: None,
            })
        })
        .collect()
}

/// Collects the operations of a module per function; a function starts at its
/// `i_func_label`, and the operations before the first one form the first range.
struct Collect {
    functions: Vec<Vec<SpecificOp>>,
}

impl OpSink for Collect {
    fn emit(
        &mut self,
        _state: &mut LoaderState<'_>,
        op: u16,
        specific: u16,
        operands: &[SpecificOperand],
    ) -> Result<(), String> {
        if i32::from(op) == erts_tables::GENOP_I_FUNC_LABEL_1
            && self.functions.last().is_some_and(|range| !range.is_empty())
        {
            self.functions.push(Vec::new());
        }
        self.functions
            .last_mut()
            .expect("a first range")
            .push(SpecificOp {
                op,
                specific,
                operands: operands.to_vec(),
            });
        Ok(())
    }
}

/// Transforms a module like `load_code` of erts and returns its operations per function; the
/// operations before the first function label (the module preamble) form the first range.
pub fn transform_module(beam: &BeamFile) -> Result<Vec<Vec<SpecificOp>>, LoadCodeError> {
    transform_module_with_line_breakpoints(beam, false)
}

/// Like [`transform_module`] for a node whose debugger instruments line breakpoints.
// Port of erts/emulator/beam/predicates.tab (instrumenting_line_breakpoints), OTP-29.1.1.
pub fn transform_module_with_line_breakpoints(
    beam: &BeamFile,
    instrument_line_breakpoints: bool,
) -> Result<Vec<Vec<SpecificOp>>, LoadCodeError> {
    collect_module(beam, instrument_line_breakpoints, false)
}

/// Like [`transform_module_with_line_breakpoints`], but arithmetic operations keep the `Type`
/// chunk entry of their register operands as [`SpecificOperand::TypedX`] and `TypedY`.
pub fn transform_module_typed(
    beam: &BeamFile,
    instrument_line_breakpoints: bool,
) -> Result<Vec<Vec<SpecificOp>>, LoadCodeError> {
    collect_module(beam, instrument_line_breakpoints, true)
}

fn collect_module(
    beam: &BeamFile,
    instrument_line_breakpoints: bool,
    typed: bool,
) -> Result<Vec<Vec<SpecificOp>>, LoadCodeError> {
    let mut arena = TransformArena::new();
    let mut sink = Collect {
        functions: vec![Vec::new()],
    };
    load_code(
        beam,
        instrument_line_breakpoints,
        typed,
        &mut arena,
        &mut sink,
    )?;
    sink.functions.retain(|range| !range.is_empty());
    Ok(sink.functions)
}

/// The compiled transformation programs as text (see `tests/erts_programs.rs`).
#[doc(hidden)]
pub fn erts_programs_dump() -> &'static str {
    include_str!(concat!(env!("OUT_DIR"), "/erts_programs.txt"))
}

/// The text of a global atom, as [`SpecificOperand::Atom`] names one.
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
