//! Module tables of an OTP 29 BEAM file: imports, exports, literals, lambdas, line and debug tables.
#[cfg(test)]
use arinsal_term_test_symbols as _;

use arinsal_beam::{BeamFile, Instr as BeamInstr, Operand};
use arinsal_spec::Opcode;
use arinsal_term::{Atom, Term, TermBuilder, VecHeap, from_owned, global_atoms};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

// ---- vm_funs ----
mod funs;
pub use funs::{beamfile_chunk, module_uniq};

fn is_line_debug_instruction(file: &BeamFile, instruction: &BeamInstr) -> bool {
    instruction.op == Opcode::DebugLine
        && matches!(instruction.args.first(), Some(Operand::Atom(index)) if file.atom(*index).is_some_and(|kind| kind != "entry"))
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
    /// Native record definitions decoded from this module's `Recs` chunk.
    pub records: Vec<arinsal_beam::NativeRecord>,
    /// `[Definition | Defaults]` literal of each of `records`, in the module's literal area.
    pub record_defs: Vec<Term>,
    /// Resolved imports.
    pub imports: Vec<Import>,
    /// Replaceable exports.
    pub exports: Vec<Arc<ExportSlot>>,
    /// Export slots indexed by stable atom identities and arity.
    pub export_atoms: HashMap<(Atom, u32), usize>,
    /// Module string table used by bit syntax string segments.
    pub strings: Box<[u8]>,
    /// Literal file-name lists indexed by source filename.
    pub line_file_terms: HashMap<String, Term>,
    /// Function names and arities at their `func_info` instruction offsets.
    pub functions: Vec<(usize, &'static str, u8)>,
    /// Function atoms parallel to `functions`.
    pub function_atoms: Vec<Atom>,
    /// Functions whose code starts with `nif_start`: the stubs `erlang:load_nif/2` may bind.
    /// `None` when the module has no `nif_start` at all, in which case any function may.
    // Port of erts `BeamCodeHeader.are_nifs` (erts/emulator/beam/beam_code.h:127), OTP-29.1.1.
    pub nif_stubs: Option<Vec<(&'static str, u8)>>,
    /// The NIF body bound to each function of `functions` (an index into the node's native
    /// function table), or [`NO_NIF_BODY`]. Written by the loader for static NIFs and by
    /// `load_nif`.
    // Port of erts/emulator/beam/erl_nif.c (the call_nif code `load_nif_1st_finisher` patches
    // behind a NIF function's prologue), OTP-29.1.1.
    pub nif_bodies: Box<[AtomicU32]>,
    /// Original function entry indices parallel to `exports`.
    pub export_entry_targets: Box<[usize]>,
    /// Coverage state allocated only when coverage was enabled at load time.
    pub coverage: Option<Coverage>,
    /// Transient line coverage tables consumed by native code finalization.
    // Port of erts/emulator/beam/jit/asm_load.c (LoaderState coverage fields), OTP-29.1.1.
    pub coverage_load_state: Option<CoverageLoadState>,
    /// Whether this module was loaded with OTP's line breakpoint instrumentation.
    pub line_breakpoints_supported: bool,
    /// Retained compiler debug points as `(instruction, line, live-register-count)`.
    pub debug_line_points: Vec<(usize, u32, u16)>,
    /// `(DbgB item index, line)` of each debug line probe, in code order.
    pub debug_line_items: Vec<(u32, u32)>,
    /// Synthetic `error_handler:breakpoint/3` import used by debug breakpoints.
    pub debug_breakpoint_import: u32,
    _literals: LiteralArea,
    /// Module literals by BEAM literal index, in this module's literal area. Native code
    /// of the module refers to these same terms, like erts' single literal area per module.
    literal_terms: Arc<HashMap<u32, Term>>,
}
/// The value of a [`Module::nif_bodies`] slot with no NIF body.
pub const NO_NIF_BODY: u32 = u32::MAX;

fn unbound_nif_bodies(count: usize) -> Box<[AtomicU32]> {
    (0..count).map(|_| AtomicU32::new(NO_NIF_BODY)).collect()
}

impl Clone for Module {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            name_atom: self.name_atom,
            records: self.records.clone(),
            record_defs: self.record_defs.clone(),
            imports: self.imports.clone(),
            exports: self.exports.clone(),
            export_atoms: self.export_atoms.clone(),
            strings: self.strings.clone(),
            line_file_terms: self.line_file_terms.clone(),
            functions: self.functions.clone(),
            function_atoms: self.function_atoms.clone(),
            nif_stubs: self.nif_stubs.clone(),
            nif_bodies: self
                .nif_bodies
                .iter()
                .map(|body| AtomicU32::new(body.load(Ordering::Acquire)))
                .collect(),
            export_entry_targets: self.export_entry_targets.clone(),
            coverage: self.coverage.clone(),
            coverage_load_state: self.coverage_load_state.clone(),
            line_breakpoints_supported: self.line_breakpoints_supported,
            debug_line_points: self.debug_line_points.clone(),
            debug_line_items: self.debug_line_items.clone(),
            debug_breakpoint_import: self.debug_breakpoint_import,
            _literals: self._literals.clone(),
            literal_terms: Arc::clone(&self.literal_terms),
        }
    }
}

/// A module's literal heap, shared by every clone of the module and by its native code.
/// Purge hands the heap to the literal-area release queue and empties the slot, so the module
/// table entry and native code no longer keep literal refc binaries alive.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal:purge_module_2 -> literal area
// queued for release, erts_queue_release_literals), OTP-29.1.1.
#[derive(Clone)]
pub struct LiteralArea(Arc<std::sync::Mutex<Option<Arc<VecHeap>>>>);

impl LiteralArea {
    fn new(heap: VecHeap) -> Self {
        Self(Arc::new(std::sync::Mutex::new(Some(Arc::new(heap)))))
    }

    fn empty() -> Self {
        Self(Arc::new(std::sync::Mutex::new(None)))
    }

    /// Removes the literal heap from the module; `None` when it was already released.
    pub fn take(&self) -> Option<Arc<VecHeap>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Transfers the loader's literal heap to the code header when emission finishes.
    // Port of erts/emulator/beam/jit/asm_load.c (beam_load_finish_emit), OTP-29.1.1.
    pub fn install(&self, heap: Arc<VecHeap>) {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        assert!(slot.is_none(), "the loader still owns the literal heap");
        *slot = Some(heap);
    }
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
#[derive(Clone)]
pub struct Coverage {
    /// Mode selected when the module was loaded.
    pub mode: CoverageMode,
    /// Allocation addressed by `BeamCodeHeader.coverage` and emitted probes.
    storage: CoverageStorage,
}

/// Line coverage state that belongs to the loader until `beam_load_finalize_code`.
// Port of erts/emulator/beam/jit/asm_load.c (LoaderState line_instr, line_coverage_valid,
// loc_index_to_cover_id), OTP-29.1.1.
#[derive(Clone, Default)]
pub struct CoverageLoadState {
    /// `line_coverage_len`, the number of line items actually emitted by the loader.
    pub line_coverage_len: usize,
    /// `line_coverage_valid`, indexed by the emitted `BeamCodeLineItem` index.
    pub line_coverage_valid: Option<Box<[u8]>>,
    /// `loc_index_to_cover_id`, allocated for line-counter coverage.
    pub loc_index_to_cover_id: Option<Box<[u32]>>,
    /// The `current_li - 1` slot for each executable-line op, in loader order.
    pub executable_line_indices: Box<[usize]>,
}

#[derive(Clone)]
enum CoverageStorage {
    Flags(Arc<[AtomicU8]>),
    Counters(Arc<[AtomicU64]>),
}

impl Coverage {
    fn new(mode: CoverageMode, count: usize) -> Self {
        let storage = match mode {
            CoverageMode::Function | CoverageMode::Line => CoverageStorage::Flags(
                (0..count)
                    .map(|_| AtomicU8::new(0))
                    .collect::<Vec<_>>()
                    .into(),
            ),
            CoverageMode::FunctionCounters | CoverageMode::LineCounters => {
                CoverageStorage::Counters(
                    (0..count)
                        .map(|_| AtomicU64::new(0))
                        .collect::<Vec<_>>()
                        .into(),
                )
            }
            CoverageMode::None => CoverageStorage::Counters(Arc::from([])),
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
        self.strings = Box::new([]);
        self.line_file_terms = HashMap::new();
        self.functions = Vec::new();
        self.function_atoms = Vec::new();
        self.nif_stubs = None;
        self.nif_bodies = Box::new([]);
        self.export_entry_targets = Box::new([]);
        self.coverage = None;
        self.coverage_load_state = None;
        self.line_breakpoints_supported = false;
        self.debug_line_points = Vec::new();
        self.debug_line_items = Vec::new();
        self.debug_breakpoint_import = 0;
        self.literal_terms = Arc::new(HashMap::new());
        self._literals = LiteralArea::empty();
    }

    /// Retain this code version's literal heap for process root scanning.
    pub fn literal_area(&self) -> LiteralArea {
        self._literals.clone()
    }

    /// The literal-area term of BEAM literal `index` (every literal of the file is decoded when
    /// the module is loaded, as `beamfile_read` does).
    pub fn literal_term(&self, index: u32) -> Option<Term> {
        self.literal_terms.get(&index).copied()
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
    /// The NIF body bound to function `ordinal`, if any.
    pub fn nif_body(&self, ordinal: usize) -> Option<u32> {
        let body = self.nif_bodies.get(ordinal)?.load(Ordering::Acquire);
        (body != NO_NIF_BODY).then_some(body)
    }
    /// Binds NIF body `index` to function `ordinal`.
    pub fn set_nif_body(&self, ordinal: usize, index: u32) {
        if let Some(slot) = self.nif_bodies.get(ordinal) {
            slot.store(index, Ordering::Release);
        }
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
/// when the module gets no coverage. `file` must have its instructions decoded.
// Port of erts/emulator/beam/jit/asm_load.c:73-135 (beam_load_prepare_emit: coverage mode and
// table allocation) and :681-711, :752-769 (the table slots of executable_line / functions),
// OTP-29.1.1.
pub fn native_coverage(
    file: &BeamFile,
    requested_mode: CoverageMode,
) -> Result<Option<(Coverage, CoverageLoadState)>, LoadError> {
    let scan = scan_coverage(file, requested_mode)?;
    if !scan.coverage_enabled {
        return Ok(None);
    }
    let coverage_count = match scan.coverage_mode {
        CoverageMode::Function | CoverageMode::FunctionCounters => {
            file.code.function_count as usize
        }
        CoverageMode::Line | CoverageMode::LineCounters => scan.line_coverage_allocation_len,
        CoverageMode::None => 0,
    };
    let coverage = Coverage::new(scan.coverage_mode, coverage_count);
    let load_state = CoverageLoadState {
        line_coverage_len: scan.line_coverage_len,
        line_coverage_valid: scan.line_coverage_valid,
        loc_index_to_cover_id: scan.loc_index_to_cover_id,
        executable_line_indices: scan.executable_line_indices.into_boxed_slice(),
    };
    Ok(Some((coverage, load_state)))
}

/// Installs the debugger line metadata of a module whose code goes to BeamAsm only and was
/// loaded with line breakpoint instrumentation: whether it supports line breakpoints, its
/// debug points and the `DbgB` item of each. A point is keyed by the entry slot of its
/// function in the numbering [`Module::finish_native`] gives (`2 * ordinal + 1`), as the
/// module has no instruction stream. `file` must have its instructions decoded.
// Port of erts/emulator/beam/jit/asm_load.c:714-737 (i_debug_line entries of the line table)
// and erl_debugger.c (the per-function line sets), OTP-29.1.1.
pub fn set_native_debug_lines(module: &mut Module, file: &BeamFile) {
    let mut ordinal = None::<usize>;
    let mut points = Vec::new();
    let mut items = Vec::new();
    for instruction in &file.code.instructions {
        if instruction.op == Opcode::FuncInfo {
            ordinal = Some(ordinal.map_or(0, |ordinal| ordinal + 1));
            continue;
        }
        if !is_line_debug_instruction(file, instruction) {
            continue;
        }
        let Some(ordinal) = ordinal else { continue };
        let kind = instruction.args.first().and_then(|operand| match operand {
            Operand::Atom(index) => file.atom(*index),
            _ => None,
        });
        let line = instruction
            .args
            .get(1)
            .and_then(|operand| match operand {
                Operand::U(index) => usize::try_from(*index).ok(),
                _ => None,
            })
            .and_then(|index| {
                file.lines
                    .as_ref()
                    .and_then(|table| index.checked_sub(1).and_then(|i| table.items.get(i)))
            })
            .and_then(|item| u32::try_from(item.line).ok());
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
    module.line_breakpoints_supported = file
        .code
        .instructions
        .iter()
        .any(|instruction| is_line_debug_instruction(file, instruction));
    module.debug_line_points = points;
    module.debug_line_items = items;
}

/// Whether a module loaded now gets coverage tables (asm_load.c:79-95 resolves its mode to
/// something other than none).
pub fn coverage_enabled_for(file: &BeamFile, requested_mode: CoverageMode) -> bool {
    !matches!(
        effective_coverage_mode(file, requested_mode),
        CoverageMode::None
    )
}

// Port of erts/emulator/beam/jit/asm_load.c:79-95, OTP-29.1.1.
fn effective_coverage_mode(file: &BeamFile, requested_mode: CoverageMode) -> CoverageMode {
    match (file.lines.as_ref(), requested_mode) {
        (Some(lines), _) if lines.flags & 2 != 0 => CoverageMode::LineCounters,
        (lines, CoverageMode::Line | CoverageMode::LineCounters)
            if lines.is_none_or(|lines| lines.flags & 1 == 0) =>
        {
            CoverageMode::None
        }
        (_, mode) => mode,
    }
}

/// What the first pass over the instructions finds: the module's coverage mode and table
/// layout.
struct CoverageScan {
    coverage_mode: CoverageMode,
    coverage_enabled: bool,
    line_coverage_len: usize,
    line_coverage_allocation_len: usize,
    line_coverage_valid: Option<Box<[u8]>>,
    loc_index_to_cover_id: Option<Box<[u32]>>,
    executable_line_indices: Vec<usize>,
}

/// Adds one loader line item, preserving `add_line_entry`'s duplicate rule.
// Port of erts/emulator/beam/jit/asm_load.c (add_line_entry), OTP-29.1.1.
fn add_coverage_line_entry(
    current_li: &mut usize,
    previous_location: &mut Option<u32>,
    location: u32,
    insert_duplicates: bool,
    has_line_items: bool,
    instruction_count: usize,
) -> Result<Option<usize>, LoadError> {
    if !has_line_items {
        return Ok(None);
    }
    if !insert_duplicates && *current_li != 0 && *previous_location == Some(location) {
        return Ok(current_li.checked_sub(1));
    }
    if *current_li >= instruction_count {
        return Err(LoadError::Limit);
    }
    let index = *current_li;
    *current_li += 1;
    *previous_location = Some(location);
    Ok(Some(index))
}

fn scan_coverage(file: &BeamFile, requested_mode: CoverageMode) -> Result<CoverageScan, LoadError> {
    let coverage_mode = effective_coverage_mode(file, requested_mode);
    let coverage_enabled = matches!(
        coverage_mode,
        CoverageMode::Function
            | CoverageMode::FunctionCounters
            | CoverageMode::Line
            | CoverageMode::LineCounters
    );
    let line_mode = matches!(
        coverage_mode,
        CoverageMode::Line | CoverageMode::LineCounters
    );
    let line_coverage_allocation_len = if line_mode {
        file.lines
            .as_ref()
            .map_or(0, |lines| lines.instruction_count as usize)
    } else {
        0
    };
    let has_line_items = file
        .lines
        .as_ref()
        .is_some_and(|lines| !lines.items.is_empty());
    let mut line_coverage_valid =
        line_mode.then(|| vec![0; line_coverage_allocation_len].into_boxed_slice());
    let mut loc_index_to_cover_id = (coverage_mode == CoverageMode::LineCounters)
        .then(|| vec![0; line_coverage_allocation_len].into_boxed_slice());
    let mut executable_line_indices = Vec::new();
    let mut current_li = 0;
    let mut previous_location = None;
    for (instruction_index, instruction) in file.code.instructions.iter().enumerate() {
        if !line_mode {
            continue;
        }
        if instruction.op == Opcode::Line
            && let Some(Operand::U(location)) = instruction.args.first()
            && *location != 0
            && let Ok(location) = u32::try_from(*location)
            && file.lines.as_ref().is_some_and(|lines| {
                location
                    .checked_sub(1)
                    .and_then(|index| lines.items.get(index as usize))
                    .is_some_and(|item| u32::try_from(item.line).is_ok())
            })
        {
            let _ = add_coverage_line_entry(
                &mut current_li,
                &mut previous_location,
                location,
                file.code
                    .instructions
                    .get(instruction_index + 1)
                    .is_some_and(|next| next.op == Opcode::FuncInfo),
                has_line_items,
                line_coverage_allocation_len,
            )?;
        } else if instruction.op == Opcode::DebugLine
            && let Some(Operand::U(location)) = instruction.args.get(1)
            && let Ok(location) = u32::try_from(*location)
            && file.lines.as_ref().is_some_and(|lines| {
                location
                    .checked_sub(1)
                    .and_then(|index| lines.items.get(index as usize))
                    .is_some_and(|item| u32::try_from(item.line).is_ok_and(|line| line != 0))
            })
        {
            let _ = add_coverage_line_entry(
                &mut current_li,
                &mut previous_location,
                location,
                true,
                has_line_items,
                line_coverage_allocation_len,
            )?;
        } else if instruction.op == Opcode::ExecutableLine {
            let location = instruction.args.first().and_then(|arg| match arg {
                Operand::U(value) => u32::try_from(*value).ok(),
                _ => None,
            });
            let cover_id = instruction.args.get(1).and_then(|arg| match arg {
                Operand::U(value) => u32::try_from(*value).ok(),
                _ => None,
            });
            if let (Some(location), Some(cover_id)) = (location, cover_id) {
                let index = add_coverage_line_entry(
                    &mut current_li,
                    &mut previous_location,
                    location,
                    false,
                    has_line_items,
                    line_coverage_allocation_len,
                )?
                .ok_or(LoadError::Limit)?;
                line_coverage_valid.as_mut().ok_or(LoadError::Limit)?[index] = 1;
                if let Some(cover_ids) = loc_index_to_cover_id.as_mut() {
                    cover_ids[index] = cover_id;
                }
                executable_line_indices.push(index);
            }
        }
    }
    Ok(CoverageScan {
        coverage_mode,
        coverage_enabled,
        line_coverage_len: current_li,
        line_coverage_allocation_len,
        line_coverage_valid,
        loc_index_to_cover_id,
        executable_line_indices,
    })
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
    /// Whether a `nif_start` follows the entry label.
    pub nif_stub: bool,
}

/// Build `ERTS_GLOBAL_LIT_ERL_FILE_SUFFIX`, the list `".erl"`.
// Port of erts/emulator/beam/beam_file.c (beamfile_init), OTP-29.1.1. Guarded by a `Once`
// because a VM can boot more than once in one process.
pub fn beamfile_init() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let mut build = arinsal_term::global_literal_allocate(8);
        let suffix = TermBuilder::new(&mut build)
            .string_to_list(".erl")
            .expect("file suffix literal");
        arinsal_term::set_global_erl_file_suffix(build.register(suffix));
    });
}

/// The tables of a function-only module, before its code is emitted: the atoms, literals,
/// lambdas, imports and records that `beam_load_prepare_emit` and `beamfile_read` of erts have
/// built when `load_code` starts. The function table, the exports and the lambda targets come
/// from [`Module::finish_native`], once the emitter has seen the functions
/// (`beam_load_finalize_code`). erts has no other form of a module: its code goes from
/// `beamfile_read` through the transform engine to the emitter.
pub fn load_native(file: &BeamFile) -> Result<Module, LoadError> {
    // Port of erts/emulator/beam/beam_file.c:242-291, OTP-29.1.1.
    let atom_ids = file_atoms(file)?;
    let name_atom = Atom(atom_ids[0]);
    let (mut literals, literal_terms) = decode_literals(file)?;
    let mut imports = build_imports(file)?;
    let debug_breakpoint_import = push_breakpoint_import(&mut imports)?;
    // The file names of the line table, as the terms stack traces carry.
    let mut line_file_terms = HashMap::new();
    if let Some(table) = &file.lines {
        let default = format!("{}.erl", file.module);
        // Port of beam_file.c (beamfile_read_lines): the implicit entry is the module
        // name's characters with ERTS_GLOBAL_LIT_ERL_FILE_SUFFIX as the tail.
        let term = TermBuilder::new(&mut literals)
            .string_to_list_with_tail(&file.module, arinsal_term::global_erl_file_suffix())
            .map_err(|_| LoadError::Limit)?;
        line_file_terms.insert(default.clone(), term);
        let names = table
            .names
            .iter()
            .map(String::as_str)
            .filter(|name| !name.is_empty());
        for name in names {
            if !line_file_terms.contains_key(name) {
                let term = TermBuilder::new(&mut literals)
                    .string_to_list(name)
                    .map_err(|_| LoadError::Limit)?;
                line_file_terms.insert(name.to_owned(), term);
            }
        }
    }
    let record_defs = build_record_defs(file, name_atom, &mut literals)?;
    Ok(Module {
        name: file.module.clone(),
        name_atom,
        records: file.records.clone(),
        record_defs,
        imports,
        exports: Vec::new(),
        export_atoms: HashMap::new(),
        strings: file.strings.clone().into_boxed_slice(),
        line_file_terms,
        functions: Vec::new(),
        function_atoms: Vec::new(),
        nif_stubs: None,
        nif_bodies: unbound_nif_bodies(0),
        export_entry_targets: Box::new([]),
        coverage: None,
        coverage_load_state: None,
        line_breakpoints_supported: false,
        debug_line_points: Vec::new(),
        debug_line_items: Vec::new(),
        debug_breakpoint_import,
        _literals: LiteralArea::new(literals),
        literal_terms: Arc::new(literal_terms),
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
        let mut labels = HashMap::with_capacity(found.len());
        let mut functions = Vec::with_capacity(found.len());
        let mut function_atoms = Vec::with_capacity(found.len());
        let mut nif_stubs: Option<Vec<(&'static str, u8)>> = None;
        for function in found {
            let name = global_atoms()
                .text(function.atom)
                .ok_or(LoadError::Index("atom", function.atom.0))?;
            // A native-only module has no instruction stream; a function is named by the
            // virtual offset of its `func_info` slot, two per function, and its entry is the one
            // after.
            let start = 2 * functions.len();
            functions.push((start, name, function.arity));
            function_atoms.push(function.atom);
            if function.nif_stub {
                nif_stubs
                    .get_or_insert_with(Vec::new)
                    .push((name, function.arity));
            }
            labels.insert(function.entry_label, start + 1);
        }
        for lambda in &file.lambdas {
            if !labels.contains_key(&lambda.label) {
                return Err(LoadError::Index("label", lambda.label));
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
        self.nif_bodies = unbound_nif_bodies(functions.len());
        self.functions = functions;
        self.function_atoms = function_atoms;
        self.nif_stubs = nif_stubs;
        Ok(())
    }
}

/// Port of erts/emulator/beam/beam_file.c:1373 (parse_decompressed_literals), OTP-29.1.1: the
/// literal chunk is decoded in index order right after the atom chunk, so atoms first seen in
/// literals get erts' table indices.
pub(crate) fn decode_literals(file: &BeamFile) -> Result<(VecHeap, HashMap<u32, Term>), LoadError> {
    let mut literals = VecHeap::new_literal();
    let mut literal_terms = HashMap::with_capacity(file.literals.len());
    for (index, raw) in file.literals.iter().enumerate() {
        // A literal that does not decode fails the load, as `LoadAssert(!is_non_value(value))`
        // does in erts.
        let term = arinsal_term::decode_literal(&raw.0, &mut literals)
            .ok_or(LoadError::Index("literal", index as u32))?;
        literal_terms.insert(index as u32, term);
    }
    Ok((literals, literal_terms))
}

/// The global atom of each entry of the atom table of `file`, put once per file.
// Port of erts/emulator/beam/beam_file.c (parse_atom_chunk), OTP-29.1.1.
pub fn file_atoms(file: &BeamFile) -> Result<&[u32], LoadError> {
    file.resolved_atoms(|names| {
        global_atoms()
            .intern_all(names.iter())
            .map(|atoms| atoms.into_iter().map(|atom| atom.0).collect())
            .map_err(|(index, _)| LoadError::Atom(names.get(index).unwrap_or_default().to_owned()))
    })
}

/// The import table of a module.
pub(crate) fn build_imports(file: &BeamFile) -> Result<Vec<Import>, LoadError> {
    let atom_ids = file_atoms(file)?;
    file.imports
        .iter()
        .map(|item| {
            let module_atom = Atom(
                *atom_ids
                    .get(item.module_atom as usize - 1)
                    .ok_or(LoadError::Index("atom", item.module_atom))?,
            );
            let function_atom = Atom(
                *atom_ids
                    .get(item.function_atom as usize - 1)
                    .ok_or(LoadError::Index("atom", item.function_atom))?,
            );
            // The names are the text of the atoms the file's table put.
            let module = global_atoms()
                .text(module_atom)
                .ok_or(LoadError::Index("atom", item.module_atom))?;
            let function = global_atoms()
                .text(function_atom)
                .ok_or(LoadError::Index("atom", item.function_atom))?;
            Ok(Import {
                module_atom,
                function_atom,
                module,
                function,
                arity: item.arity as u8,
            })
        })
        .collect::<Result<Vec<_>, LoadError>>()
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

/// The export slots of a module; `labels` maps an entry label to its code index.
pub(crate) fn build_exports(
    file: &BeamFile,
    labels: &HashMap<u32, usize>,
) -> Result<Vec<Arc<ExportSlot>>, LoadError> {
    let atom_ids = file_atoms(file)?;
    file.exports
        .iter()
        .map(|item| {
            let target = *labels
                .get(&item.label)
                .ok_or(LoadError::Index("label", item.label))?;
            let module_atom = Atom(atom_ids[0]);
            let function_atom = Atom(
                *atom_ids
                    .get(item.function_atom as usize - 1)
                    .ok_or(LoadError::Index("atom", item.function_atom))?,
            );
            let names = global_atoms();
            Ok(Arc::new(ExportSlot {
                module: names.text(module_atom).ok_or(LoadError::Index("atom", 1))?,
                function: names
                    .text(function_atom)
                    .ok_or(LoadError::Index("atom", item.function_atom))?,
                arity: item.arity as u8,
                module_atom,
                function_atom,
                target_index: target,
            }))
        })
        .collect::<Result<Vec<_>, LoadError>>()
}

/// The definition and default values of every record live in the module's literal area.
pub(crate) fn build_record_defs(
    file: &BeamFile,
    name_atom: Atom,
    literals: &mut VecHeap,
) -> Result<Vec<Term>, LoadError> {
    let mut record_defs = Vec::with_capacity(file.records.len());
    for record in &file.records {
        let name = global_atoms()
            .intern(&record.name)
            .map_err(|_| LoadError::Limit)?;
        let mut fields = Vec::with_capacity(record.fields.len());
        for (field, default) in &record.fields {
            let field = global_atoms().intern(field).map_err(|_| LoadError::Limit)?;
            let default = default
                .as_ref()
                .map(|default| from_owned(default, &mut *literals))
                .transpose()
                .map_err(|_| LoadError::Limit)?;
            fields.push((field, default));
        }
        let cons = TermBuilder::new(&mut *literals)
            .native_record_literal(name_atom, name, record.is_exported, &fields)
            .map_err(|_| LoadError::Limit)?;
        record_defs.push(cons);
    }
    Ok(record_defs)
}
