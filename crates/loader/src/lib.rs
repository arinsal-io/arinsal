//! Module tables of an OTP 29 BEAM file: imports, exports, literals, lambdas, line and debug tables.
#[cfg(test)]
use arinsal_term_test_symbols as _;

use arinsal_beam::{BeamFile, Instr as BeamInstr, Operand};
use arinsal_spec::Opcode;
use arinsal_term::{Atom, LiteralAreaOwner, Term, global_atoms};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64};

// ---- vm_funs ----
mod funs;
pub use funs::beamfile_chunk;

fn is_line_debug_instruction(file: &BeamFile, instruction: &BeamInstr) -> bool {
    instruction.op == Opcode::DebugLine
        && matches!(instruction.args.first(), Some(Operand::Atom(index)) if atom_text(file, *index).is_some_and(|kind| kind != "entry"))
}

/// The text of atom table entry `index` of `file`.
fn atom_text(file: &BeamFile, index: u32) -> Option<&'static str> {
    global_atoms().text(file.atom(index as usize)?)
}

/// Resolved external call.
#[derive(Clone)]
pub struct Import {
    /// Module name: the text of `module_atom`.
    pub module: &'static str,
    /// Function name: the text of `function_atom`.
    pub function: &'static str,
    /// Module atom resolved while loading the BEAM import.
    pub module_atom: Atom,
    /// Function atom resolved while loading the BEAM import.
    pub function_atom: Atom,
    /// Arity.
    pub arity: u8,
}

/// An exported function of a module.
pub struct ExportSlot {
    /// Module name: the text of `module_atom`.
    pub module: &'static str,
    /// Function name: the text of `function_atom`.
    pub function: &'static str,
    /// Arity.
    pub arity: u8,
    /// Module atom index used by the VM export table.
    pub module_atom: Atom,
    /// Function atom index used by the VM export table.
    pub function_atom: Atom,
    target_index: usize,
}
impl ExportSlot {
    /// Entry offset of the exported function.
    pub fn target(&self) -> usize {
        self.target_index
    }
}

/// Executable module and its out-of-line data.
pub struct Module {
    /// Module atom text.
    pub name: String,
    /// Module atom resolved while loading this code.
    pub name_atom: Atom,
    /// The name of each native record definition of this module's `Recs` chunk.
    pub records: Vec<Atom>,
    /// `[Definition | Defaults]` literal of each of `records`, in the module's literal area.
    pub record_defs: Vec<Term>,
    /// Resolved imports.
    pub imports: Vec<Import>,
    /// Replaceable exports.
    pub exports: Vec<Arc<ExportSlot>>,
    /// Export slots indexed by stable atom identities and arity.
    pub export_atoms: HashMap<(Atom, u32), usize>,
    /// Function names and arities at their `func_info` instruction offsets.
    pub functions: Vec<(usize, &'static str, u8)>,
    /// Function atoms parallel to `functions`.
    pub function_atoms: Vec<Atom>,
    /// Original function entry indices parallel to `exports`.
    pub export_entry_targets: Box<[usize]>,
    /// Whether this module was loaded with OTP's line breakpoint instrumentation.
    pub line_breakpoints_supported: bool,
    /// Retained compiler debug points as `(instruction, line, live-register-count)`.
    pub debug_line_points: Vec<(usize, u32, u16)>,
    /// `(DbgB item index, line)` of each debug line probe, in code order.
    pub debug_line_items: Vec<(u32, u32)>,
    /// Synthetic `error_handler:breakpoint/3` import used by debug breakpoints.
    pub debug_breakpoint_import: u32,
}

/// Coverage modes accepted by `code:set_coverage_mode/1`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CoverageMode {
    /// No coverage instrumentation.
    #[default]
    None,
    /// Function flags.
    Function,
    /// Function counters.
    FunctionCounters,
    /// Executable-line flags.
    Line,
    /// Executable-line counters.
    LineCounters,
}

/// Atomic coverage storage updated by BeamAsm code.
pub struct Coverage {
    /// Mode selected when the module was loaded.
    pub mode: CoverageMode,
    /// Allocation addressed by `BeamCodeHeader.coverage` and emitted probes.
    storage: CoverageStorage,
}

/// Line coverage state that belongs to the loader until `beam_load_finalize_code`.
// Port of erts/emulator/beam/jit/asm_load.c (LoaderState line_instr, line_coverage_valid,
// loc_index_to_cover_id), OTP-29.1.1.
#[derive(Default)]
pub struct CoverageLoadState {
    /// `line_coverage_len`, the number of line items actually emitted by the loader.
    pub line_coverage_len: usize,
    /// `line_coverage_valid`, indexed by the emitted `BeamCodeLineItem` index.
    pub line_coverage_valid: Option<Box<[u8]>>,
    /// `loc_index_to_cover_id`, allocated for line-counter coverage.
    pub loc_index_to_cover_id: Option<Box<[u32]>>,
}

enum CoverageStorage {
    Flags(Box<[AtomicU8]>),
    Counters(Box<[AtomicU64]>),
}

impl Coverage {
    fn new(mode: CoverageMode, count: usize) -> Self {
        let storage = match mode {
            CoverageMode::Function | CoverageMode::Line => CoverageStorage::Flags(
                (0..count)
                    .map(|_| AtomicU8::new(0))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            ),
            CoverageMode::FunctionCounters | CoverageMode::LineCounters => {
                CoverageStorage::Counters(
                    (0..count)
                        .map(|_| AtomicU64::new(0))
                        .collect::<Vec<_>>()
                        .into_boxed_slice(),
                )
            }
            CoverageMode::None => CoverageStorage::Counters(Box::new([])),
        };
        Self { mode, storage }
    }

    /// Whether this mode stores one-byte flags rather than machine-word counters.
    pub fn stores_flags(&self) -> bool {
        matches!(&self.storage, CoverageStorage::Flags(_))
    }

    /// Base allocation stored in `BeamCodeHeader.coverage`.
    // Port of erts/emulator/beam/jit/asm_load.c (coverage allocation transfer), OTP-29.1.1.
    pub fn base_address(&self) -> usize {
        match &self.storage {
            CoverageStorage::Flags(values) => values.as_ptr() as usize,
            CoverageStorage::Counters(values) => values.as_ptr() as usize,
        }
    }

    /// Stable address of a probe retained by this code version.
    pub fn probe_address(&self, index: usize) -> Option<usize> {
        Some(match &self.storage {
            CoverageStorage::Flags(values) => values.get(index)?.as_ptr() as usize,
            CoverageStorage::Counters(values) => values.get(index)?.as_ptr() as usize,
        })
    }
}

impl Module {
    /// Drop code and code-specific metadata after no process can reference this version.
    /// Callers must queue its literal area first; export and lambda entries remain alive.
    // Port of erts/emulator/beam/beam_bif_load.c
    // (erts_internal_purge_module_2 complete frees old.code_hdr), OTP-29.1.1.
    pub fn release_code(&mut self) {
        self.records = Vec::new();
        self.record_defs = Vec::new();
        self.imports = Vec::new();
        self.export_atoms = HashMap::new();
        self.functions = Vec::new();
        self.function_atoms = Vec::new();
        self.export_entry_targets = Box::new([]);
        self.line_breakpoints_supported = false;
        self.debug_line_points = Vec::new();
        self.debug_line_items = Vec::new();
        self.debug_breakpoint_import = 0;
    }

    /// Moves the file's literal area (`beamfile_move_literals`) and keeps the record
    /// definitions.
    // Port of erts/emulator/beam/jit/asm_load.c (beam_load_finish_emit), OTP-29.1.1.
    pub fn finish_literals(&mut self, file: &mut BeamFile) -> LiteralAreaOwner {
        let area = arinsal_beam::beamfile_move_literals(file);
        self.record_defs = file
            .record
            .entries()
            .iter()
            .map(|record| arinsal_beam::beamfile_get_literal(file, record.def_literal))
            .collect();
        area
    }

    /// Find an exported function and arity.
    pub fn export(&self, function: &str, arity: u32) -> Option<usize> {
        self.export_slot(function, arity).map(ExportSlot::target)
    }
    /// Find the atomic export entry for a function and arity.
    pub fn export_slot(&self, function: &str, arity: u32) -> Option<&ExportSlot> {
        self.exports
            .iter()
            .find(|e| e.function == function && u32::from(e.arity) == arity)
            .map(Arc::as_ref)
    }
    /// Find an export using stable atom identities.
    #[inline]
    pub fn export_slot_atom(&self, function: Atom, arity: u32) -> Option<&ExportSlot> {
        self.export_atoms
            .get(&(function, arity))
            .and_then(|index| self.exports.get(*index))
            .map(Arc::as_ref)
    }
    /// Name and arity of the function containing a code offset.
    pub fn function_at(&self, ip: usize) -> Option<(&str, u8)> {
        self.functions
            .iter()
            .rev()
            .find(|(start, _, _)| *start <= ip)
            .map(|(_, name, arity)| (*name, *arity))
    }
    /// The ordinal in `functions` of the function whose entry is code offset `entry`.
    pub fn function_by_entry(&self, entry: usize) -> Option<usize> {
        let index = self
            .functions
            .partition_point(|(start, _, _)| start.saturating_add(1) < entry);
        (self.functions.get(index)?.0.saturating_add(1) == entry).then_some(index)
    }
    /// Atom and arity of the function containing a code offset.
    pub fn function_atom_at(&self, ip: usize) -> Option<(Atom, u8)> {
        let index = self.functions.partition_point(|(start, _, _)| *start <= ip);
        let index = index.checked_sub(1)?;
        Some((*self.function_atoms.get(index)?, self.functions[index].2))
    }
}

/// Malformed module or exhausted atom table.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    /// Invalid index.
    #[error("invalid {0} index {1}")]
    Index(&'static str, u32),
    /// Atom table rejected an atom.
    #[error("atom table rejected {0}")]
    Atom(String),
    /// Module exceeds an internal limit.
    #[error("module exceeds instruction index limit")]
    Limit,
}

/// The coverage table of a module whose code goes to BeamAsm only: the counters the emitted
/// `emit_coverage` sequences update and the metadata `code:get_coverage/2` reports. `None`
/// when the module gets no coverage. The emitter fills the line tables.
// Port of erts/emulator/beam/jit/asm_load.c:73-135 (beam_load_prepare_emit: coverage mode and
// table allocation) and :681-711, :752-769 (the table slots of executable_line / functions),
// OTP-29.1.1.
pub fn native_coverage(
    file: &BeamFile,
    requested_mode: CoverageMode,
) -> Option<(Coverage, CoverageLoadState)> {
    let mode = effective_coverage_mode(file, requested_mode);
    let coverage_count = match mode {
        CoverageMode::Function | CoverageMode::FunctionCounters => {
            file.code.function_count as usize
        }
        CoverageMode::Line | CoverageMode::LineCounters => file.lines.instruction_count as usize,
        CoverageMode::None => return None,
    };
    let coverage = Coverage::new(mode, coverage_count);
    let load_state = CoverageLoadState {
        line_coverage_len: 0,
        line_coverage_valid: matches!(mode, CoverageMode::Line | CoverageMode::LineCounters)
            .then(|| vec![0; coverage_count].into_boxed_slice()),
        loc_index_to_cover_id: (mode == CoverageMode::LineCounters)
            .then(|| vec![0; coverage_count].into_boxed_slice()),
    };
    Some((coverage, load_state))
}

/// Installs the debugger line metadata of a module whose code goes to BeamAsm only and was
/// loaded with line breakpoint instrumentation: whether it supports line breakpoints, its
/// debug points and the `DbgB` item of each. A point is keyed by the entry slot of its
/// function in the numbering [`Module::finish_native`] gives (`2 * ordinal + 1`), as the
/// module has no instruction stream. `file` must have its instructions decoded.
// Port of erts/emulator/beam/jit/asm_load.c:714-737 (i_debug_line entries of the line table)
// and erl_debugger.c (the per-function line sets), OTP-29.1.1.
pub fn set_native_debug_lines(module: &mut Module, file: &BeamFile, input: &[u8]) {
    let instructions = arinsal_beam::disasm::decode(file, input).unwrap_or_default();
    let mut ordinal = None::<usize>;
    let mut points = Vec::new();
    let mut items = Vec::new();
    for instruction in &instructions {
        if instruction.op == Opcode::FuncInfo {
            ordinal = Some(ordinal.map_or(0, |ordinal| ordinal + 1));
            continue;
        }
        if !is_line_debug_instruction(file, instruction) {
            continue;
        }
        let Some(ordinal) = ordinal else { continue };
        let kind = instruction.args.first().and_then(|operand| match operand {
            Operand::Atom(index) => atom_text(file, *index),
            _ => None,
        });
        let line = instruction
            .args
            .get(1)
            .and_then(|operand| match operand {
                Operand::U(index) => usize::try_from(*index).ok(),
                _ => None,
            })
            .filter(|&index| index > 0)
            .and_then(|index| file.lines.items().get(index))
            .and_then(|item| u32::try_from(item.location).ok());
        let live = instruction.args.get(3).and_then(|operand| match operand {
            Operand::U(live) => u16::try_from(*live).ok(),
            _ => None,
        });
        if kind == Some("line")
            && let (Some(line), Some(live)) = (line, live)
            && line > 0
        {
            points.push((2 * ordinal + 1, line, live));
            if let Some(Operand::U(index)) = instruction.args.get(2)
                && let Some(index) = index.checked_sub(1)
            {
                items.push((index as u32, line));
            }
        }
    }
    module.line_breakpoints_supported = instructions
        .iter()
        .any(|instruction| is_line_debug_instruction(file, instruction));
    module.debug_line_points = points;
    module.debug_line_items = items;
}

// Port of erts/emulator/beam/jit/asm_load.c:79-95, OTP-29.1.1.
fn effective_coverage_mode(file: &BeamFile, requested_mode: CoverageMode) -> CoverageMode {
    let flags = file.lines.flags;
    match requested_mode {
        _ if flags & arinsal_beam::BEAMFILE_FORCE_LINE_COUNTERS != 0 => CoverageMode::LineCounters,
        CoverageMode::Line | CoverageMode::LineCounters
            if flags & arinsal_beam::BEAMFILE_EXECUTABLE_LINE == 0 =>
        {
            CoverageMode::None
        }
        mode => mode,
    }
}

/// What the emitter found out about one function: the facts [`Module::finish_native`] builds the
/// function table, the exports and the lambda targets from.
#[derive(Clone, Copy, Debug)]
pub struct NativeFunction {
    /// The global atom of the function name.
    pub atom: Atom,
    /// Function arity.
    pub arity: u8,
    /// The entry label: the label that follows the function's `func_info`.
    pub entry_label: u32,
}

/// The tables of a function-only module, before its code is emitted: the atoms, literals,
/// lambdas, imports and records that `beam_load_prepare_emit` and `beamfile_read` of erts have
/// built when `load_code` starts. The function table, the exports and the lambda targets come
/// from [`Module::finish_native`], once the emitter has seen the functions
/// (`beam_load_finalize_code`). erts has no other form of a module: its code goes from
/// `beamfile_read` through the transform engine to the emitter.
pub fn load_native(file: &BeamFile) -> Result<Module, LoadError> {
    let name_atom = file.module_atom();
    let mut imports = build_imports(file)?;
    let debug_breakpoint_import = push_breakpoint_import(&mut imports)?;
    Ok(Module {
        name: global_atoms()
            .text(name_atom)
            .ok_or(LoadError::Index("atom", name_atom.0))?
            .to_owned(),
        name_atom,
        records: file
            .record
            .entries()
            .iter()
            .filter_map(|record| record.name.as_atom())
            .collect(),
        record_defs: Vec::new(),
        imports,
        exports: Vec::new(),
        export_atoms: HashMap::new(),
        functions: Vec::new(),
        function_atoms: Vec::new(),
        export_entry_targets: Box::new([]),
        line_breakpoints_supported: false,
        debug_line_points: Vec::new(),
        debug_line_items: Vec::new(),
        debug_breakpoint_import,
    })
}

impl Module {
    /// Whether this module came from [`load_native`] and still awaits
    /// [`finish_native`](Self::finish_native).
    pub fn awaits_native_functions(&self) -> bool {
        self.functions.is_empty()
    }

    /// Completes the module that [`load_native`] began with what the emitter found: the function
    /// table, the NIF stubs, the exports and the targets of the lambdas.
    // Port of erts/emulator/beam/jit/asm_load.c:1177-1260 (beam_load_finalize_code: the code
    // header's function table, then `erts_export_put` per export), OTP-29.1.1.
    pub fn finish_native(
        &mut self,
        file: &BeamFile,
        found: &[NativeFunction],
    ) -> Result<(), LoadError> {
        if 2 * found.len() > u32::MAX as usize {
            return Err(LoadError::Limit);
        }
        let label_count = file.code.label_count as usize;
        let mut labels = vec![usize::MAX; label_count + 1];
        let mut functions = Vec::with_capacity(found.len());
        let mut function_atoms = Vec::with_capacity(found.len());
        let names = global_atoms();
        for function in found {
            let name = names
                .text(function.atom)
                .ok_or(LoadError::Index("atom", function.atom.0))?;
            // A native-only module has no instruction stream; a function is named by the
            // virtual offset of its `func_info` slot, two per function, and its entry is the one
            // after.
            let start = 2 * functions.len();
            functions.push((start, name, function.arity));
            function_atoms.push(function.atom);
            let lbl = function.entry_label as usize;
            if lbl >= labels.len() {
                labels.resize(lbl + 1, usize::MAX);
            }
            labels[lbl] = start + 1;
        }
        for lambda in file.lambdas.entries() {
            if labels
                .get(lambda.label as usize)
                .copied()
                .unwrap_or(usize::MAX)
                == usize::MAX
            {
                return Err(LoadError::Index("label", lambda.label as u32));
            }
            let arity = lambda
                .arity
                .checked_sub(lambda.num_free)
                .ok_or(LoadError::Limit)?;
            u8::try_from(arity).map_err(|_| LoadError::Limit)?;
        }
        let exports = build_exports(file, &labels)?;
        self.export_atoms = exports
            .iter()
            .enumerate()
            .map(|(index, export)| ((export.function_atom, u32::from(export.arity)), index))
            .collect();
        self.export_entry_targets = exports
            .iter()
            .map(|export| export.target())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        self.exports = exports;
        self.functions = functions;
        self.function_atoms = function_atoms;
        Ok(())
    }
}

/// The import table of a module, with one extra slot reserved for `error_handler:breakpoint/3`.
pub(crate) fn build_imports(file: &BeamFile) -> Result<Vec<Import>, LoadError> {
    let names = global_atoms();
    let mut imports = Vec::with_capacity(file.imports.count() + 1);
    for item in file.imports.entries() {
        let atom = |term: Term| term.as_atom().ok_or(LoadError::Index("atom", 0));
        let (module_atom, function_atom) = (atom(item.module)?, atom(item.function)?);
        // The names are the text of the atoms the file's table put.
        let module = names
            .text(module_atom)
            .ok_or(LoadError::Index("atom", module_atom.0))?;
        let function = names
            .text(function_atom)
            .ok_or(LoadError::Index("atom", function_atom.0))?;
        imports.push(Import {
            module_atom,
            function_atom,
            module,
            function,
            arity: item.arity as u8,
        });
    }
    Ok(imports)
}

/// The import every module gets for `error_handler:breakpoint/3`.
pub(crate) fn push_breakpoint_import(imports: &mut Vec<Import>) -> Result<u32, LoadError> {
    let index = u32::try_from(imports.len()).map_err(|_| LoadError::Limit)?;
    imports.push(Import {
        module: "error_handler",
        function: "breakpoint",
        module_atom: global_atoms()
            .intern("error_handler")
            .map_err(|_| LoadError::Atom("error_handler".into()))?,
        function_atom: global_atoms()
            .intern("breakpoint")
            .map_err(|_| LoadError::Atom("breakpoint".into()))?,
        arity: 3,
    });
    Ok(index)
}

/// The export slots of a module; `labels` maps an entry label to its code index (`usize::MAX` if absent).
pub(crate) fn build_exports(
    file: &BeamFile,
    labels: &[usize],
) -> Result<Vec<Arc<ExportSlot>>, LoadError> {
    let module_atom = file.module_atom();
    let names = global_atoms();
    let module = names
        .text(module_atom)
        .ok_or(LoadError::Index("atom", module_atom.0))?;
    let mut exports = Vec::with_capacity(file.exports.count());
    for item in file.exports.entries() {
        let target = labels
            .get(item.label as usize)
            .copied()
            .filter(|&target| target != usize::MAX)
            .ok_or(LoadError::Index("label", item.label as u32))?;
        let function_atom = item.function.as_atom().ok_or(LoadError::Index("atom", 0))?;
        exports.push(Arc::new(ExportSlot {
            module,
            function: names
                .text(function_atom)
                .ok_or(LoadError::Index("atom", function_atom.0))?,
            arity: item.arity as u8,
            module_atom,
            function_atom,
            target_index: target,
        }));
    }
    Ok(exports)
}
