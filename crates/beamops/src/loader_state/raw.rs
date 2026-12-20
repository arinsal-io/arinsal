//! `LoaderState` of erts/emulator/beam/jit/load.h with the tables `beam_load_prepare_emit`
//! allocates in `ERTS_ALC_T_PREPARED_CODE` and `beam_load_prepared_dtor` frees. All `unsafe`
//! of the loader state is here.
// Port of erts/emulator/beam/jit/load.h:29-108 (Label, LineInstr, struct LoaderState_) and
// jit/asm_load.c:47-195, 221-316 (beam_load_prepare_emit, beam_load_prepared_dtor), OTP-29.1.1.

use crate::beam_code::{BeamCodeHeader, CoverageMode};
use crate::beam_op::{BeamOpAllocator, BeamOpArg, OpId};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_beam::{BEAMFILE_EXECUTABLE_LINE, BEAMFILE_FORCE_LINE_COUNTERS, BeamFile};
use arinsal_spec::erl_bif_table::{BIF_SIZE, BifEntry};
use arinsal_term::{Atom, ExportEntry, Term};
use std::ffi::c_void;
use std::ptr::{self, NonNull};

// Port of erts/emulator/beam/export.h:175-181 (erts_active_export_entry) and
// erl_bif_table.h (bif_table), OTP-29.1.1: the loader reads the active export table and
// `bif_table` directly, as `beam_load_prepare_emit` and the transform predicates do.
// SAFETY: the VM defines both symbols with the types below (checked against the aliases at
// each definition) and builds the BIF exports in erl_init, before a module is prepared.
unsafe extern "Rust" {
    /// `erts_active_export_entry(m, f, a)`.
    pub safe fn erts_active_export_entry(mfa: (Atom, Atom, u32)) -> Option<&'static ExportEntry>;
    /// `bif_table`.
    pub safe static bif_table: [BifEntry; BIF_SIZE];
    /// `erts_send_error_to_logger(gleader, dsbuf)` of utils.c.
    pub safe fn erts_send_error_to_logger(gleader: arinsal_term::Term, text: &str);
}

/// Signature of `erts_send_error_to_logger` (global.h), checked at its definition.
pub type ErtsSendErrorToLoggerFn = fn(arinsal_term::Term, &str);

/// Signature of `erts_active_export_entry`, checked at its definition.
pub type ErtsActiveExportEntryFn = fn((Atom, Atom, u32)) -> Option<&'static ExportEntry>;
/// Type of `bif_table`, checked at its definition.
pub type BifTable = [BifEntry; BIF_SIZE];

const _: ErtsActiveExportEntryFn = erts_active_export_entry;
const _: ErtsSendErrorToLoggerFn = erts_send_error_to_logger;
const _: fn() -> &'static BifTable = || &bif_table;

/// `INVALID_LAMBDA_INDEX`.
pub(crate) const INVALID_LAMBDA_INDEX: i32 = -1;

/// `Label`: what the loader remembers per label.
// Port of erts/emulator/beam/jit/load.h:29-35 (Label), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Label {
    /// `value`: non-zero once an emitted `label` instruction defined the label.
    pub value: u64,
    pub looprec_targeted: i32,
    /// `lambda_index`, [`INVALID_LAMBDA_INDEX`] when no lambda starts here.
    pub lambda_index: i32,
}

/// `LineInstr`: a code offset and the source location there.
// Port of erts/emulator/beam/jit/load.h:41-44 (LineInstr), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineInstr {
    /// `pos`.
    pub pos: i32,
    /// `loc`.
    pub loc: i32,
}

/// `ERTS_SWORD_MAX`: a lambda whose literal fun has not been made.
pub(crate) const NO_LAMBDA_LITERAL: i64 = i64::MAX;

/// The prepared-code allocation holds the source until finalization transfers it
/// with the executable region. The magic binary still has the size of `LoaderState_`.
// Anchor: erts/emulator/beam/jit/asm_load.c (beam_load_prepare_emit, beam_load_prepared_dtor),
// OTP-29.1.1.
#[repr(C)]
struct PreparedCodeHeader {
    header: BeamCodeHeader,
    tier2_source: Option<crate::BeamReplaySource>,
}

/// `struct LoaderState_` of the BeamAsm loader: the module file `beamfile_read` read (`beam`),
/// the generic instruction chain and its allocator, and the tables the emit fills. erts keeps
/// it in a magic binary (`erts_alloc_loader_state`); a node wraps it in its magic payload.
// Port of erts/emulator/beam/jit/load.h:47-108 (struct LoaderState_), OTP-29.1.1.
#[repr(C)]
pub struct LoaderState {
    /// `group_leader`.
    pub group_leader: u64,
    /// `module`: the module atom the caller expects.
    pub module: u64,
    /// `function`.
    pub function: u64,
    /// `arity`.
    pub arity: u32,
    /// `specific_op`.
    pub specific_op: i32,
    /// `code_hdr`: the `BeamCodeHeader` of the executable region, set by `beam_load_finish_emit`.
    pub code_hdr: *const u8,
    /// `load_hdr`: the code header the loader builds, in `ERTS_ALC_T_PREPARED_CODE`.
    load_hdr: *mut PreparedCodeHeader,
    /// `codev_size`.
    pub codev_size: i32,
    /// `ci`.
    pub ci: i32,
    /// `labels`, `beam.code.label_count` entries.
    labels: *mut Label,
    /// `loaded_size`.
    pub loaded_size: u32,
    /// `may_load_nif`.
    pub(crate) may_load_nif: i32,
    /// `on_load`: the `on_load` entry point, if any.
    pub on_load: *const u8,
    /// `max_opcode`.
    pub max_opcode: u32,
    /// `genop`: the head of the generic instruction chain.
    pub(crate) genop: Option<OpId>,
    /// `bif_imports`, `beam.imports.count` entries.
    bif_imports: *mut Option<&'static BifEntry>,
    /// `line_instr`.
    line_instr: *mut LineInstr,
    /// `current_li`.
    pub current_li: u32,
    /// `func_line`.
    func_line: *mut u32,
    /// `coverage`.
    coverage: *mut u8,
    /// `line_coverage_valid`.
    line_coverage_valid: *mut u8,
    /// `current_index`.
    pub current_index: u32,
    /// `loc_index_to_cover_id`.
    loc_index_to_cover_id: *mut u32,
    /// `lambda_literals`, `beam.lambdas.count` entries.
    lambda_literals: *mut i64,
    /// `ba`: the module assembler.
    pub ba: *mut c_void,
    /// `executable_region`: the emitted code until `beam_load_finalize_code` takes it.
    pub executable_region: *const c_void,
    /// `writable_region`.
    pub writable_region: *mut u8,
    /// `function_number`.
    pub(crate) function_number: i32,
    /// `last_label`.
    pub last_label: i32,
    /// `op_allocator`.
    pub(crate) ops: BeamOpAllocator,
    /// `beam`: the file `beamfile_read` read, freed by `beam_load_prepared_dtor`.
    pub beam: BeamFile,
}

const _: () = {
    assert!(std::mem::size_of::<LoaderState>() == 568);
    assert!(std::mem::align_of::<LoaderState>() == 8);
};

impl Default for LoaderState {
    fn default() -> Self {
        Self::new()
    }
}

impl LoaderState {
    /// The zeroed state of `erts_alloc_loader_state`.
    // Port of erts/emulator/beam/beam_load.c:77-96 (erts_alloc_loader_state), OTP-29.1.1.
    pub fn new() -> Self {
        Self {
            group_leader: 0,
            module: 0,
            function: Term::NON_VALUE.word(),
            arity: 0,
            specific_op: -1,
            code_hdr: ptr::null(),
            load_hdr: ptr::null_mut(),
            codev_size: 0,
            ci: 0,
            labels: ptr::null_mut(),
            loaded_size: 0,
            may_load_nif: 0,
            on_load: ptr::null(),
            max_opcode: 0,
            genop: None,
            bif_imports: ptr::null_mut(),
            line_instr: ptr::null_mut(),
            current_li: 0,
            func_line: ptr::null_mut(),
            coverage: ptr::null_mut(),
            line_coverage_valid: ptr::null_mut(),
            current_index: 0,
            loc_index_to_cover_id: ptr::null_mut(),
            lambda_literals: ptr::null_mut(),
            ba: ptr::null_mut(),
            executable_region: ptr::null(),
            writable_region: ptr::null_mut(),
            function_number: 0,
            last_label: 0,
            // `beamopallocator_init(&stp->op_allocator)`.
            ops: BeamOpAllocator::default(),
            beam: BeamFile::default(),
        }
    }

    /// The code header, the labels, the lambda literals, the (empty) BIF imports and the line
    /// tables of `beam_load_prepare_emit`. `Err(label)` when the label of a lambda is defined
    /// twice or is not a label of the module; what was allocated is freed by
    /// [`Self::beam_load_prepared_dtor`].
    // Port of erts/emulator/beam/jit/asm_load.c:47-195 (beam_load_prepare_emit), OTP-29.1.1.
    pub(crate) fn prepare_tables(
        &mut self,
        debugger_flags: u64,
        erts_coverage_mode: CoverageMode,
    ) -> Result<(), i32> {
        debug_assert!(self.load_hdr.is_null() && self.labels.is_null());
        let num_functions = self.beam.code.function_count as usize;
        self.codev_size = num_functions as i32 + 1;
        let flags = self.beam.lines.flags;
        let coverage_mode = if flags & BEAMFILE_FORCE_LINE_COUNTERS != 0 {
            CoverageMode::LineCounters
        } else if flags & BEAMFILE_EXECUTABLE_LINE == 0
            && matches!(
                erts_coverage_mode,
                CoverageMode::Line | CoverageMode::LineCounters
            )
        {
            // A line coverage mode is enabled, but there are no executable_line instructions
            // in this module: no coverage for it.
            CoverageMode::None
        } else {
            erts_coverage_mode
        };
        let mut line_coverage_len = 0;
        match coverage_mode {
            CoverageMode::Function => {
                self.coverage = alloc_new(ErtsAlcType::CODE_COVERAGE, num_functions, |_| 0_u8);
            }
            CoverageMode::FunctionCounters => {
                self.coverage =
                    alloc_new(ErtsAlcType::CODE_COVERAGE, num_functions, |_| 0_u64).cast::<u8>();
            }
            CoverageMode::Line | CoverageMode::LineCounters => {
                let alloc_size = self.beam.lines.instruction_count as usize;
                self.coverage = if coverage_mode == CoverageMode::Line {
                    alloc_new(ErtsAlcType::CODE_COVERAGE, alloc_size, |_| 0_u8)
                } else {
                    alloc_new(ErtsAlcType::CODE_COVERAGE, alloc_size, |_| 0_u64).cast::<u8>()
                };
                self.line_coverage_valid =
                    alloc_new(ErtsAlcType::CODE_COVERAGE, alloc_size, |_| 0_u8);
                if coverage_mode == CoverageMode::LineCounters {
                    self.loc_index_to_cover_id =
                        alloc_new(ErtsAlcType::CODE_COVERAGE, alloc_size, |_| u32::MAX);
                }
                line_coverage_len = alloc_size as u64;
            }
            CoverageMode::None => {}
        }
        self.load_hdr = prepared_new(1, |_| PreparedCodeHeader {
            header: BeamCodeHeader {
                num_functions: num_functions as u64,
                debugger_flags,
                coverage_mode: coverage_mode as u64,
                line_coverage_len,
                ..BeamCodeHeader::default()
            },
            tier2_source: None,
        });
        self.ci = num_functions as i32 + 1;
        // `init_label`.
        self.labels = prepared_new(self.beam.code.label_count as usize, |_| Label {
            value: 0,
            looprec_targeted: 0,
            lambda_index: INVALID_LAMBDA_INDEX,
        });
        self.lambda_literals = prepared_new(self.beam.lambdas.count(), |_| NO_LAMBDA_LITERAL);
        for i in 0..self.beam.lambdas.count() {
            let lambda_label = self.beam.lambdas.entries()[i].label;
            let Some(label) = self.labels_mut().get_mut(lambda_label as usize) else {
                return Err(lambda_label);
            };
            if label.lambda_index != INVALID_LAMBDA_INDEX {
                return Err(lambda_label);
            }
            label.lambda_index = i as i32;
        }
        self.bif_imports = prepared_new(self.beam.imports.count(), |_| None);
        for i in 0..self.beam.imports.count() {
            let import = &self.beam.imports.entries()[i];
            let mfa = (
                import.module.as_atom().expect("import module atom"),
                import.function.as_atom().expect("import function atom"),
                import.arity as u32,
            );
            if let Some(export) = erts_active_export_entry(mfa)
                && let Ok(bif_number) = usize::try_from(export.bif_number())
            {
                // `BIF_load_nif_2`, a constant of the generated bif table.
                const BIF_LOAD_NIF_2: u16 = super::bif_id("load_nif_2");
                if bif_number == usize::from(BIF_LOAD_NIF_2) {
                    self.may_load_nif = 1;
                }
                tables_mut(self).bif_imports[i] = Some(&bif_table[bif_number]);
            }
        }
        self.current_li = 0;
        if !self.beam.lines.items().is_empty() {
            self.line_instr = prepared_new(self.beam.lines.instruction_count as usize, |_| {
                LineInstr { pos: 0, loc: 0 }
            });
            self.func_line = prepared_new(num_functions, |_| 0_u32);
        }
        Ok(())
    }

    /// `f(tmp_op->op, tmp_op->a, stp)` with `tmp_op = stp->genop`, as `load_code` hands the
    /// selected instruction to `beam_load_emit_op(stp, tmp_op)`, which massages `tmp_op->a`
    /// in place.
    ///
    /// # Safety
    ///
    /// `f` must not change the chain of generic instructions while it holds the operands: it
    /// must not call [`LoadCode`](crate::LoadCode)'s methods, [`Self::select_specific`] or
    /// [`Self::beamopallocator_dtor`] on `stp`, which free or rewrite operations. It may report
    /// a load error ([`Self::beam_load_error`]): with `specific_op` set the report reads only
    /// the operation's opcode, by its raw field, never the operands.
    // Port of erts/emulator/beam/beam_load.c:648-650 (load_code), OTP-29.1.1.
    pub unsafe fn with_genop<R>(
        &mut self,
        f: impl FnOnce(u16, &mut [BeamOpArg], &mut LoaderState) -> R,
    ) -> R {
        let genop = self.genop.expect("the chain has an instruction");
        let op: *mut crate::beam_op::BeamOp = self.ops.op_mut(genop);
        // SAFETY: `op` is in a `LOADER_TMP` block of `stp->op_allocator`, not inside `stp`, and
        // its operands are its own `def_args` or a block of their own. The blocks stay until
        // `beamopallocator_dtor`, and the caller guarantees `f` neither frees nor rewrites an
        // operation through `stp`, so the operands view is the only access to them while it
        // lives.
        let (opcode, args) = unsafe { ((*op).op as u16, (*op).args_arity_mut()) };
        f(opcode, args, self)
    }

    /// `stp->labels`.
    pub(crate) fn labels(&self) -> &[Label] {
        tables(self).labels
    }

    /// `stp->labels`, to update.
    pub(crate) fn labels_mut(&mut self) -> &mut [Label] {
        tables_mut(self).labels
    }

    /// `stp->lambda_literals`.
    pub(crate) fn lambda_literal_slots(&self) -> &[i64] {
        tables(self).lambda_literals
    }

    /// `stp->lambda_literals`, to update.
    pub(crate) fn lambda_literal_slots_mut(&mut self) -> &mut [i64] {
        tables_mut(self).lambda_literals
    }

    /// `stp->bif_imports`.
    pub(crate) fn bif_imports(&self) -> &[Option<&'static BifEntry>] {
        tables(self).bif_imports
    }

    /// `stp->line_instr[0..current_li]`: the line instructions recorded so far, empty for a
    /// module without line items.
    pub fn line_instr(&self) -> &[LineInstr] {
        &tables(self).line_instr[..self.current_li as usize]
    }

    /// `stp->line_instr`, every slot.
    pub(crate) fn line_instr_slots_mut(&mut self) -> &mut [LineInstr] {
        tables_mut(self).line_instr
    }

    /// `stp->func_line`: the first line instruction of each function, empty for a module
    /// without line items.
    pub fn func_line(&self) -> &[u32] {
        tables(self).func_line
    }

    /// `stp->func_line`, to update.
    pub(crate) fn func_line_mut(&mut self) -> &mut [u32] {
        tables_mut(self).func_line
    }

    /// `stp->coverage`: the table the emitted coverage counters update, 0 without coverage.
    pub fn coverage(&self) -> usize {
        self.coverage as usize
    }

    /// `stp->line_coverage_valid[loc_index] = 1` and, for line counters,
    /// `stp->loc_index_to_cover_id[loc_index] = cover_id`.
    // Port of erts/emulator/beam/jit/asm_load.c:686-711 (beam_load_emit_op,
    // op_executable_line_II), OTP-29.1.1.
    pub fn set_line_coverage(&mut self, loc_index: u32, cover_id: u32) {
        let tables = tables_mut(self);
        tables.line_coverage_valid[loc_index as usize] = 1;
        if let Some(slot) = tables.loc_index_to_cover_id.get_mut(loc_index as usize) {
            *slot = cover_id;
        }
    }

    /// `stp->load_hdr->literal_area = literal_area`: the prepared code owns the literal area
    /// `beamfile_move_literals` filled, which the dtor releases unless the code is finalized.
    // Port of erts/emulator/beam/jit/asm_load.c:1061-1063 (beam_load_finish_emit), OTP-29.1.1.
    pub fn set_literal_area(&mut self, literal_area: arinsal_term::LiteralAreaOwner) {
        let hdr = self
            .load_hdr_mut()
            .expect("load_hdr of beam_load_prepare_emit");
        debug_assert!(hdr.literal_area.is_null());
        hdr.literal_area = literal_area.into_raw();
    }

    /// Transfers ownership of the coverage tables to the prepared code (`stp->load_hdr`).
    // Port of erts/emulator/beam/jit/asm_load.c:1002-1008 (beam_load_finish_emit), OTP-29.1.1.
    pub fn transfer_coverage(&mut self) {
        let coverage = std::mem::replace(&mut self.coverage, ptr::null_mut());
        let valid = std::mem::replace(&mut self.line_coverage_valid, ptr::null_mut());
        let ids = std::mem::replace(&mut self.loc_index_to_cover_id, ptr::null_mut());
        let hdr = self
            .load_hdr_mut()
            .expect("load_hdr of beam_load_prepare_emit");
        hdr.coverage = coverage as usize;
        hdr.line_coverage_valid = valid as usize;
        hdr.loc_index_to_cover_id = ids as usize;
    }

    /// The tables `beam_load_finalize_code` hands to the module instance: the code header of
    /// the executable region owns the literal area, `are_nifs` and the coverage tables from
    /// now on, and purge frees them (`beam_load_purge_aux`).
    // Port of erts/emulator/beam/jit/asm_load.c:1267-1272 (beam_load_finalize_code),
    // OTP-29.1.1.
    pub fn release_code_tables(&mut self) {
        if let Some(hdr) = self.load_hdr_mut() {
            hdr.literal_area = ptr::null_mut();
            hdr.are_nifs = 0;
            hdr.coverage = 0;
            hdr.line_coverage_valid = 0;
            hdr.loc_index_to_cover_id = 0;
        }
    }

    /// `stp->load_hdr`, `None` before `beam_load_prepare_emit`.
    pub fn load_hdr(&self) -> Option<&BeamCodeHeader> {
        tables(self).load_hdr
    }

    /// `stp->load_hdr`, to update.
    pub fn load_hdr_mut(&mut self) -> Option<&mut BeamCodeHeader> {
        tables_mut(self).load_hdr
    }

    fn prepared_header_mut(&mut self) -> Option<&mut PreparedCodeHeader> {
        // SAFETY: prepare_tables initializes this allocation, and the exclusive loader
        // state borrow covers it until beam_load_prepared_dtor takes the pointer back.
        unsafe { self.load_hdr.as_mut() }
    }

    /// Keep the replay source with the prepared code after native emission.
    pub fn set_tier2_source(&mut self, source: crate::BeamReplaySource) {
        self.prepared_header_mut()
            .expect("captured source has a prepared header")
            .tier2_source = Some(source);
    }

    /// Transfer the source to the loaded instance on finalization.
    pub fn take_tier2_source(&mut self) -> Option<crate::BeamReplaySource> {
        self.prepared_header_mut()?.tier2_source.take()
    }

    /// `stp->load_hdr->are_nifs`, `None` while no function started with `nif_start`.
    pub(crate) fn are_nifs(&self) -> Option<&[u8]> {
        tables(self).are_nifs
    }

    /// `stp->load_hdr->are_nifs[index] = 1`, allocating the zeroed table on first use.
    // Port of erts/emulator/beam/jit/asm_load.c:651-661 (beam_load_emit_op, op_nif_start),
    // OTP-29.1.1.
    pub(crate) fn set_are_nif(&mut self, index: usize) {
        let hdr = self
            .load_hdr_mut()
            .expect("load_hdr of beam_load_prepare_emit");
        if hdr.are_nifs == 0 {
            hdr.are_nifs = prepared_new(hdr.num_functions as usize, |_| 0_u8) as usize;
        }
        tables_mut(self).are_nifs.expect("are_nifs")[index] = 1;
    }

    /// What the loader still owns: the file, the operation blocks, the code header with the
    /// tables it owns, and the tables. Safe to call more than once. The node frees `ba`
    /// and the executable region after these tables.
    // Port of erts/emulator/beam/jit/asm_load.c:221-297 (beam_load_prepared_dtor), OTP-29.1.1.
    pub fn beam_load_prepared_dtor(&mut self) {
        arinsal_beam::beamfile_free(&mut self.beam);
        self.ops.dtor();
        if let Some(hdr) = self.load_hdr_mut() {
            if let Some(literal_area) =
                NonNull::new(std::mem::replace(&mut hdr.literal_area, ptr::null_mut()))
            {
                // `erts_release_literal_area(hdr->literal_area)`.
                // SAFETY: `set_literal_area` gave the area to `load_hdr`, which owns it until
                // `release_code_tables` hands it to the module instance; it is taken once.
                drop(unsafe { arinsal_term::raw::take_literal_area(literal_area) });
            }
            prepared_free(std::mem::take(&mut hdr.are_nifs) as *mut u8);
            coverage_free(std::mem::take(&mut hdr.coverage) as *mut u8);
            coverage_free(std::mem::take(&mut hdr.line_coverage_valid) as *mut u8);
            coverage_free(std::mem::take(&mut hdr.loc_index_to_cover_id) as *mut u8);
        }
        drop(self.take_tier2_source());
        prepared_free(std::mem::replace(&mut self.load_hdr, ptr::null_mut()));
        prepared_free(std::mem::replace(&mut self.labels, ptr::null_mut()));
        prepared_free(std::mem::replace(
            &mut self.lambda_literals,
            ptr::null_mut(),
        ));
        prepared_free(std::mem::replace(&mut self.bif_imports, ptr::null_mut()));
        prepared_free(std::mem::replace(&mut self.line_instr, ptr::null_mut()));
        prepared_free(std::mem::replace(&mut self.func_line, ptr::null_mut()));
        coverage_free(std::mem::replace(&mut self.coverage, ptr::null_mut()));
        coverage_free(std::mem::replace(
            &mut self.line_coverage_valid,
            ptr::null_mut(),
        ));
        coverage_free(std::mem::replace(
            &mut self.loc_index_to_cover_id,
            ptr::null_mut(),
        ));
    }
}

impl Drop for LoaderState {
    fn drop(&mut self) {
        debug_assert!(self.ba.is_null() && self.executable_region.is_null());
        self.beam_load_prepared_dtor();
    }
}

/// `beam_load_purge_aux(hdr)`: frees the coverage tables the code header of a purged module
/// owns.
// Port of erts/emulator/beam/jit/asm_load.c:1278-1290 (beam_load_purge_aux), OTP-29.1.1.
pub fn beam_load_purge_aux(hdr: &BeamCodeHeader) {
    coverage_free(hdr.coverage as *mut u8);
    coverage_free(hdr.line_coverage_valid as *mut u8);
    coverage_free(hdr.loc_index_to_cover_id as *mut u8);
}

/// `erts_alloc(ERTS_ALC_T_PREPARED_CODE, count * sizeof(T))` with entry `i` set to `init(i)`;
/// null for no entries.
fn prepared_new<T>(count: usize, init: impl FnMut(usize) -> T) -> *mut T {
    alloc_new(ErtsAlcType::PREPARED_CODE, count, init)
}

/// `erts_free(ERTS_ALC_T_CODE_COVERAGE, p)` of a non-null `p`.
fn coverage_free<T>(p: *mut T) {
    if let Some(block) = NonNull::new(p.cast::<u8>()) {
        erts_free(ErtsAlcType::CODE_COVERAGE, block);
    }
}

/// `erts_alloc(ty, count * sizeof(T))` with entry `i` set to `init(i)`; null for no entries.
pub(crate) fn alloc_new<T>(
    ty: ErtsAlcType,
    count: usize,
    mut init: impl FnMut(usize) -> T,
) -> *mut T {
    debug_assert!(std::mem::align_of::<T>() <= 8);
    let size = count * std::mem::size_of::<T>();
    if size == 0 {
        return ptr::null_mut();
    }
    let Ok(block) = erts_alloc_fnf(ty, size) else {
        erts_alloc_enomem(ty, size)
    };
    let table = block.as_ptr().cast::<T>();
    for i in 0..count {
        // SAFETY: the fresh block holds `count` entries of `T`, 8-byte aligned (>= the
        // alignment of `T`); each is written once before the table is reachable.
        unsafe { table.add(i).write(init(i)) };
    }
    table
}

/// `erts_free(ERTS_ALC_T_PREPARED_CODE, p)` of a non-null `p`, a block of [`prepared_new`]
/// that its owner gives up.
fn prepared_free<T>(p: *mut T) {
    if let Some(block) = NonNull::new(p.cast::<u8>()) {
        erts_free(ErtsAlcType::PREPARED_CODE, block);
    }
}

/// The `PREPARED_CODE` tables of a loader state, with their lengths from `beam`.
struct Tables<'a> {
    load_hdr: Option<&'a BeamCodeHeader>,
    labels: &'a [Label],
    lambda_literals: &'a [i64],
    bif_imports: &'a [Option<&'static BifEntry>],
    are_nifs: Option<&'a [u8]>,
    line_instr: &'a [LineInstr],
    func_line: &'a [u32],
}

/// The tables of a loader state that the emit updates.
struct TablesMut<'a> {
    load_hdr: Option<&'a mut BeamCodeHeader>,
    line_coverage_valid: &'a mut [u8],
    loc_index_to_cover_id: &'a mut [u32],
    labels: &'a mut [Label],
    lambda_literals: &'a mut [i64],
    bif_imports: &'a mut [Option<&'static BifEntry>],
    are_nifs: Option<&'a mut [u8]>,
    line_instr: &'a mut [LineInstr],
    func_line: &'a mut [u32],
}

/// The tables of `stp`; an unallocated table is empty.
fn tables(stp: &LoaderState) -> Tables<'_> {
    let counts = (
        stp.beam.code.label_count as usize,
        stp.beam.lambdas.count(),
        stp.beam.imports.count(),
        stp.beam.lines.instruction_count as usize,
        stp.beam.code.function_count as usize,
    );
    // SAFETY: each table pointer is null or the `prepared_new` block of `prepare_tables` with
    // one initialized entry per label, lambda, import, line instruction and function of `beam`, which does not change
    // until the dtor frees the tables; `are_nifs` is null or the `num_functions` bytes of
    // `set_are_nif`. The borrow of `stp` covers the views.
    unsafe {
        let load_hdr = stp.load_hdr.as_ref().map(|prepared| &prepared.header);
        let are_nifs = load_hdr
            .map(|hdr| (hdr.are_nifs as *const u8, hdr.num_functions as usize))
            .filter(|(are_nifs, _)| !are_nifs.is_null())
            .map(|(are_nifs, len)| std::slice::from_raw_parts(are_nifs, len));
        Tables {
            load_hdr,
            labels: if stp.labels.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(stp.labels, counts.0)
            },
            lambda_literals: if stp.lambda_literals.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(stp.lambda_literals, counts.1)
            },
            bif_imports: if stp.bif_imports.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(stp.bif_imports, counts.2)
            },
            line_instr: if stp.line_instr.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(stp.line_instr, counts.3)
            },
            func_line: if stp.func_line.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(stp.func_line, counts.4)
            },
            are_nifs,
        }
    }
}

/// [`tables`], to update.
fn tables_mut(stp: &mut LoaderState) -> TablesMut<'_> {
    let counts = (
        stp.beam.code.label_count as usize,
        stp.beam.lambdas.count(),
        stp.beam.lines.instruction_count as usize,
        stp.beam.code.function_count as usize,
        stp.beam.imports.count(),
    );
    // SAFETY: as in `tables`; `line_coverage_valid` and `loc_index_to_cover_id` are null or
    // the `instruction_count` entries of `prepare_tables`, owned by `stp` until
    // `transfer_coverage`. The tables are distinct blocks and `&mut stp` makes the views
    // exclusive.
    unsafe {
        let load_hdr = stp.load_hdr.as_mut().map(|prepared| &mut prepared.header);
        let are_nifs = load_hdr
            .as_ref()
            .map(|hdr| (hdr.are_nifs as *mut u8, hdr.num_functions as usize))
            .filter(|(are_nifs, _)| !are_nifs.is_null())
            .map(|(are_nifs, len)| std::slice::from_raw_parts_mut(are_nifs, len));
        TablesMut {
            load_hdr,
            line_coverage_valid: if stp.line_coverage_valid.is_null() {
                &mut []
            } else {
                std::slice::from_raw_parts_mut(stp.line_coverage_valid, counts.2)
            },
            loc_index_to_cover_id: if stp.loc_index_to_cover_id.is_null() {
                &mut []
            } else {
                std::slice::from_raw_parts_mut(stp.loc_index_to_cover_id, counts.2)
            },
            labels: if stp.labels.is_null() {
                &mut []
            } else {
                std::slice::from_raw_parts_mut(stp.labels, counts.0)
            },
            lambda_literals: if stp.lambda_literals.is_null() {
                &mut []
            } else {
                std::slice::from_raw_parts_mut(stp.lambda_literals, counts.1)
            },
            bif_imports: if stp.bif_imports.is_null() {
                &mut []
            } else {
                std::slice::from_raw_parts_mut(stp.bif_imports, counts.4)
            },
            line_instr: if stp.line_instr.is_null() {
                &mut []
            } else {
                std::slice::from_raw_parts_mut(stp.line_instr, counts.2)
            },
            func_line: if stp.func_line.is_null() {
                &mut []
            } else {
                std::slice::from_raw_parts_mut(stp.func_line, counts.3)
            },
            are_nifs,
        }
    }
}
