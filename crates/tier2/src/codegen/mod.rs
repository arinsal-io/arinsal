//! Beyond erts: tier-2 IR lowering to region memory (x86-64 and AArch64).
//!
//! Lowers [`arinsal_opt_ir::FunctionIr`] (built by [`crate::build`] and enriched with type facts)
//! into sealed executable [`RegionMemory`] using [`arinsal_beamasm::tier2_core`] and
//! [`arinsal_beamasm::tier2_exit`]. Every SSA value has a non-interfering BEAM X home (its spill
//! slot) and lives in a register while the register allocator ([`crate::regalloc`]) keeps it there.
//! Covered ops (moves, phis, all 29 type tests and term comparisons,
//! `select_val`/`select_tuple_arity`/`jump_on_val`, branches, jumps, reduction checks, returns,
//! direct tail calls, and small-integer arithmetic with typed speculation and overflow exits) emit
//! native code; any uncovered op ends its path with an exit stub to the dominating
//! [`arinsal_opt_ir::ReexecPoint`].
// Anchors: erts/emulator/beam/jit/x86/instr_common.cpp, instr_select.cpp;
// V8 `src/maglev/maglev-code-generator.cc` (eager deopt stubs per ReexecPoint), OTP-29.1.1.

pub(crate) mod bs_cursor;
pub(crate) mod bs_peel;
pub(crate) mod bs_position;
pub(crate) mod heap;
pub(crate) mod homes;
pub(crate) mod lower;
pub(crate) mod lower_bs;

pub use homes::is_all_native_ir;

pub use lower::{LoweredRegion, emit_ir_into_assembler};

use crate::build::{BuildError, ModuleIndex};
use crate::emit::InstalledModule;
use crate::facts::{FactStats, type_fact_from_arg_type};
use crate::image::ReplayedModule;
use arinsal_beamasm::common::args::ArgLabel;
use arinsal_beamasm::common::tier2::{Tier2CodegenError, Tier2Installed};
use arinsal_beamasm::tier2_exit::Tier2EntryTargets;
use arinsal_beamops::beam_opcodes::{
    op_i_breakpoint_trampoline, op_i_func_info_IaaI, op_i_test_yield,
};
use arinsal_opt_ir::{BlockId, FunctionIr, TypeFact, ValueId, VerifyError};
use arinsal_term::{ErtsFrameLayout, erts_frame_layout};
use arinsal_tier2_rt::{
    PcMapEntry, RegionArea, RegionMemory, RegionResumePoint, SkipReason, TrapCounters,
};
use std::collections::HashMap;
use std::fmt;

/// Statistics reported for one lowered IR region.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CodegenStats {
    /// `true` when every reachable block used only native ops (zero uncovered-op exits).
    pub all_native: bool,
    /// Number of reachable IR blocks emitted.
    pub blocks_emitted: usize,
    /// Number of distinct `ReexecPoint` exit stubs emitted.
    pub exits_emitted: usize,
    /// Number of paths that ended early on an uncovered op or terminator.
    pub uncovered_exits: usize,
    /// Guards omitted (`AlwaysTrue`/`AlwaysFalse`) by facts + codegen.
    pub guards_omitted: usize,
    /// Branches folded by facts + codegen.
    pub branches_folded: usize,
    /// Switches folded by facts + codegen.
    pub switches_folded: usize,
    /// Individual switch arms pruned because facts ruled them out.
    pub dead_switch_arms_omitted: usize,
    /// Sub-checks (boxed, header tag, small-int tag, generic compare) omitted by `Tier2Fact`.
    pub subchecks_omitted: usize,
    /// Total flattened region code size in bytes.
    pub code_size: usize,
    /// Body code bytes emitted for reachable IR blocks (excluding entry/exit stubs and tables).
    pub body_code_size: usize,
    /// Small-integer arithmetic ops lowered natively.
    pub arith_ops_emitted: usize,
    /// Arithmetic ops lowered to an unconditional exit because facts rule out a small operand.
    pub arith_static_exits: usize,
    /// Operand tag tests emitted by arithmetic ops.
    pub tag_tests_emitted: usize,
    /// Operand tag tests removed because a dominating region check proved the operand small (typed
    /// speculation; facts alone kept them).
    pub tag_tests_removed_by_speculation: usize,
    /// List and tuple accesses and constructions lowered natively.
    pub list_tuple_ops_emitted: usize,
    /// Inline heap tests (`test_heap`) emitted.
    pub heap_checks_emitted: usize,
    /// Baseline heap tests an earlier combined test of their span covers.
    pub heap_checks_combined: usize,
    /// Inline heap tests whose failure collects in a stub, as the baseline `test_heap` at that
    /// point does, instead of exiting.
    pub heap_gc_points: usize,
    /// List and tuple type tests (`is_list`, `is_nonempty_list`, `is_tuple`, `test_arity`,
    /// `is_tagged_tuple`) emitted as guards or branches.
    pub type_tests_emitted: usize,
    /// List and tuple type tests removed because a dominating region test proved them.
    pub type_tests_removed_by_speculation: usize,
    /// Register allocation counters.
    pub regalloc: crate::regalloc::RegAllocStats,
    /// Loop phis whose type the self loop's entry test proves.
    pub loop_typed_phis: usize,
    /// Whether the self loop's back edges re-run its head (loop rotation).
    pub loop_rotated: bool,
    /// The install rule's reading of the region's hot paths.
    pub paths: crate::install_rule::PathVerdict,
    /// Body-context arithmetic ops wired to raise `badarith` directly from the region.
    pub direct_raises_emitted: usize,
    /// Binary-matching ops lowered natively, cursor loads and commits included.
    pub bs_ops_emitted: usize,
    /// Cursor commits emitted inline (`BsCursorCommit`); exit stubs write the others back.
    pub bs_cursor_commits: usize,
    /// Match-position accesses of the baseline the cursors replace: each binary-matching
    /// instruction reads `ErlSubBits.start` once and, when it moves the position, writes it once
    /// (install rule).
    pub bs_position_removed: usize,
    /// Match-position accesses the region adds: cursor loads and inline commits.
    pub bs_position_added: usize,
    /// `bs_get_position`/`bs_set_position` instructions the region dropped: a position read
    /// computed only where it is read, and a set back to it at an unmoved cursor ([`bs_position`]).
    pub bs_positions_dropped: usize,
    /// Guard BIF calls and `element/2` lowered in the region.
    pub bifs_emitted: usize,
    /// Arguments the region's BIF calls store into the argument vector (install rule).
    pub bif_args_stored: usize,
    /// Instructions run through their baseline emitter with the exact baseline state
    /// ([`homes::is_opaque_op`]).
    pub opaque_ops_emitted: usize,
    /// Instructions those ops' state writes and reloads add (install rule).
    pub opaque_state_moves: usize,
    /// Match cursors read back from their contexts after an opaque op.
    pub opaque_cursor_reloads: usize,
}

impl CodegenStats {
    /// Total whole tests/arms omitted by facts (`guards + branches + switches + dead arms`).
    pub const fn total_omitted_tests(&self) -> usize {
        self.guards_omitted
            + self.branches_folded
            + self.switches_folded
            + self.dead_switch_arms_omitted
    }
}

/// One tier-2 IR region compiled into sealed executable memory.
pub struct CompiledIrRegion {
    /// Function index in the module.
    pub func_index: usize,
    /// Dual-mapped, sealed executable memory owning the region, exit stubs, `.rodata` and
    /// `.addrtab`.
    pub region: RegionMemory,
    /// Flattened code size copied into `region`.
    pub code_size: usize,
    /// Executable entry address of the region.
    pub entry_addr: usize,
    /// Installed baseline entry address (`L_entry`) of this function.
    pub baseline_entry: usize,
    /// Region-offset to baseline-offset PC map entries.
    pub pc_entries: Box<[PcMapEntry]>,
    /// The return loops' resume points.
    pub resume_points: Box<[RegionResumePoint]>,
    /// The region uses guarded loop types or elides cons-recursion frames.
    pub speculative: bool,
    /// Lowering and fact-omission statistics.
    pub stats: CodegenStats,
    /// The counters the region's entry and trap exits bump.
    pub trap: TrapCounters,
}

/// What every entry into an installed region adds to the baseline entry, as its emitters
/// report it (`lower.rs`, `paths.entry_added`): the linked prologue's `jmp rel32` and the trap
/// counter's address and increment; the self loop's entry type tests come on top.
pub const REGION_ENTRY_ADDED: u32 = arinsal_beamasm::tier2_exit::TIER2_LINKED_PROLOGUE_ADDED
    + arinsal_beamasm::tier2_trap::TIER2_TRAP_COUNT_INSNS;

/// Errors returned by region code generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodegenError {
    Build(BuildError),
    EmptyFunction,
    MissingFuncInfo(usize),
    MissingPrologue(usize),
    MissingReexec(BlockId),
    /// Covered paths into a block built different heap amounts since their re-execution point.
    HeapMismatch(BlockId),
    /// A covered cycle through this block has no re-execution point: the words its heap tests
    /// must ask for have no bound.
    HeapSpanCycle(BlockId),
    /// A pass before lowering left the IR malformed.
    BrokenIr(VerifyError),
    /// The back edge from this block does not prove the types the loop head runs on.
    BackEdgeUnproven(BlockId),
    UnassignedValue(ValueId),
    TooManyHomes,
    MissingLabel {
        label: u32,
    },
    MissingLiteral {
        index: i64,
    },
    MissingImport {
        index: u32,
    },
    MissingLambda {
        index: u32,
    },
    Assembler(String),
    Alloc(String),
    /// No region memory within branch reach of the module.
    OutOfReach,
    /// The install rule rejects the function from its IR: no hot path can remove work.
    RemovesNoWork,
    /// A match context with a moved cursor leaves the region where no commit is exact.
    BsCursorEscape(BlockId),
    /// An opaque instruction at this baseline offset has no replayed instruction to emit.
    MissingImageOp {
        pc: u32,
    },
}

impl fmt::Display for CodegenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Build(e) => write!(f, "ir build: {e}"),
            Self::EmptyFunction => write!(f, "empty FunctionIr"),
            Self::MissingFuncInfo(i) => write!(f, "function {i}: missing i_func_info"),
            Self::MissingPrologue(i) => write!(f, "function {i}: missing i_breakpoint_trampoline"),
            Self::MissingReexec(b) => write!(f, "block B{}: missing dominating ReexecPoint", b.0),
            Self::HeapMismatch(b) => {
                write!(f, "block B{}: paths built different heap amounts", b.0)
            }
            Self::HeapSpanCycle(b) => {
                write!(f, "block B{}: a cycle without a re-execution point", b.0)
            }
            Self::BrokenIr(e) => write!(f, "malformed IR: {e:?}"),
            Self::BackEdgeUnproven(b) => {
                write!(
                    f,
                    "block B{}: the back edge does not prove the loop types",
                    b.0
                )
            }
            Self::UnassignedValue(v) => write!(f, "SSA value v{} has no assigned home", v.0),
            Self::TooManyHomes => write!(f, "exceeded 1023 BEAM X register home slots"),
            Self::MissingImageOp { pc } => write!(f, "no replayed instruction at offset {pc}"),
            Self::MissingLabel { label } => {
                write!(f, "external label {label} not in installed module")
            }
            Self::MissingLiteral { index } => write!(f, "literal {index} not in installed module"),
            Self::MissingImport { index } => write!(f, "import {index} not in installed module"),
            Self::MissingLambda { index } => write!(f, "lambda {index} not in installed module"),
            Self::Assembler(msg) => write!(f, "assembler: {msg}"),
            Self::Alloc(msg) => write!(f, "region alloc: {msg}"),
            Self::OutOfReach => write!(f, "no region memory within branch reach of the module"),
            Self::RemovesNoWork => write!(f, "no hot path can remove baseline work"),
            Self::BsCursorEscape(b) => {
                write!(
                    f,
                    "block B{}: match context leaves with an uncommitted position",
                    b.0
                )
            }
        }
    }
}

impl CodegenError {
    /// Classifies this failure into the `tier2_regions` skip-reason counter bucket.
    pub const fn skip_reason(&self) -> SkipReason {
        match self {
            Self::Build(BuildError::MalformedHeader) => SkipReason::MalformedHeader,
            Self::Build(BuildError::UnsupportedOp { .. }) => SkipReason::UnsupportedOp,
            Self::Build(BuildError::TooManyRegs) => SkipReason::TooManyRegs,
            Self::Build(BuildError::ForeignLabel(_)) => SkipReason::ForeignLabel,
            Self::Build(BuildError::MalformedOperand { .. }) => SkipReason::MalformedOperand,
            Self::RemovesNoWork => SkipReason::RemovesNoWork,
            Self::OutOfReach => SkipReason::OutOfReach,
            _ => SkipReason::CodegenError,
        }
    }
}

impl From<Tier2CodegenError> for CodegenError {
    fn from(e: Tier2CodegenError) -> Self {
        match e {
            Tier2CodegenError::Assembler(msg) => Self::Assembler(msg),
            Tier2CodegenError::Alloc(msg) => Self::Alloc(msg),
            Tier2CodegenError::OutOfReach => Self::OutOfReach,
            Tier2CodegenError::MissingLiteral { index } => Self::MissingLiteral { index },
            Tier2CodegenError::MissingImport { index } => Self::MissingImport { index },
            Tier2CodegenError::MissingLambda { index } => Self::MissingLambda { index },
        }
    }
}

impl From<BuildError> for CodegenError {
    fn from(e: BuildError) -> Self {
        Self::Build(e)
    }
}

/// Computes the installed baseline entry targets (`code_info`, `baseline_entry`,
/// `baseline_test_yield`, `baseline_body`) for `func_index` of `replayed`.
#[allow(non_upper_case_globals)]
pub fn entry_targets_for(
    replayed: &ReplayedModule,
    installed: &InstalledModule,
    func_index: usize,
) -> Result<Tier2EntryTargets, CodegenError> {
    let func_ops = replayed.image.function_ops(func_index);
    let func_meta = &replayed.image.functions[func_index];
    let info_pos = func_ops
        .iter()
        .position(|op| op.specific == op_i_func_info_IaaI)
        .ok_or(CodegenError::MissingFuncInfo(func_index))?;
    let bp_pos = func_ops[info_pos + 1..]
        .iter()
        .position(|op| op.specific == op_i_breakpoint_trampoline)
        .map(|off| info_pos + 1 + off)
        .ok_or(CodegenError::MissingPrologue(func_index))?;

    let mut cursor = bp_pos + 1;
    let mut yield_pos = None;
    while let Some(op) = func_ops.get(cursor) {
        if op.specific == op_i_test_yield {
            yield_pos = Some(cursor);
            cursor += 1;
            break;
        }
        if op.code.start == op.code.end {
            cursor += 1;
        } else {
            break;
        }
    }
    let body_first_off = yield_pos.map_or_else(
        || {
            func_ops
                .get(cursor)
                .map_or(func_ops[bp_pos].code.end, |o| o.code.start)
        },
        |pos| func_ops[pos].code.end,
    );

    Ok(Tier2EntryTargets {
        code_info: installed.code_hdr + func_meta.code_info as usize,
        baseline_entry: installed.code_hdr + func_ops[bp_pos].code.start as usize,
        baseline_test_yield: yield_pos
            .map(|pos| installed.code_hdr + func_ops[pos].code.start as usize),
        baseline_body: installed.code_hdr + body_first_off as usize,
    })
}

/// A function the install rule may admit: the IR its region is generated from.
pub struct RegionCandidate {
    pub func_index: usize,
    ir: FunctionIr,
    build_stats: FactStats,
    speculate: bool,
}

// The phases of a compilation are `inline(never)`. Each has one caller, so the inliner would join
// them, and the replay before them, into one function of more than a megabyte. No call is saved
// that matters, and LLVM's SSA construction takes hours for it with some recorded profiles.

/// Builds the IR of `func_index` with the module's prebuilt [`ModuleIndex`] and takes the part of
/// the install rule that needs no code: a function whose region could not remove work is
/// rejected here, from the replay alone. `speculate` is false for the recompile after an exit
/// storm.
#[inline(never)]
pub fn region_candidate(
    replayed: &ReplayedModule,
    func_index: usize,
    index: &ModuleIndex,
    speculate: bool,
) -> Result<RegionCandidate, CodegenError> {
    let (ir, build_stats) = index.build_function_with_stats(&replayed.image, func_index)?;
    ir.verify().map_err(CodegenError::BrokenIr)?;
    let ir = with_cons_loop(ir, speculate);
    if ir.cons_loop.is_some() {
        ir.verify().map_err(CodegenError::BrokenIr)?;
    }
    if !crate::install_rule::may_remove_work(&ir, REGION_ENTRY_ADDED) {
        return Err(CodegenError::RemovesNoWork);
    }
    Ok(RegionCandidate {
        func_index,
        ir,
        build_stats,
        speculate,
    })
}

/// Emits the region of `candidate` when the install rule admits it.
pub fn emit_candidate(
    jit: &arinsal_beamjit::BeamJit,
    replayed: &ReplayedModule,
    installed: &InstalledModule,
    area: Option<&'static RegionArea>,
    candidate: RegionCandidate,
) -> Result<CompiledIrRegion, CodegenError> {
    emit_compiled_ir(
        jit,
        replayed,
        installed,
        area,
        candidate.func_index,
        &candidate.ir,
        candidate.build_stats,
        candidate.speculate,
        true,
    )
}

/// Body recursion that builds a list becomes a loop where a cell takes the two words of the
/// frame it stands for: the `RA` layout's return address and `y0` (`FP_RA` frames have three
/// words, and their test would no longer decide as the cells'). The elided frames are a
/// speculation that the loop ends inside the region: the recompile after an exit storm keeps the
/// frames.
#[inline(never)]
pub fn with_cons_loop(mut ir: FunctionIr, speculate: bool) -> FunctionIr {
    if speculate
        && erts_frame_layout() == ErtsFrameLayout::Ra
        && let Ok(found) = crate::cons_loop::ConsLoop::detect(&ir)
    {
        found.into_loop(&mut ir);
    }
    ir
}

/// Emits the IR into sealed executable memory; with `require_gain`, only a region the install
/// rule admits. A recompile after an exit storm leaves loop phis untyped.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub fn emit_compiled_ir(
    jit: &arinsal_beamjit::BeamJit,
    replayed: &ReplayedModule,
    installed: &InstalledModule,
    area: Option<&'static RegionArea>,
    func_index: usize,
    ir: &FunctionIr,
    build_stats: FactStats,
    speculate: bool,
    require_gain: bool,
) -> Result<CompiledIrRegion, CodegenError> {
    let targets = entry_targets_for(replayed, installed, func_index)?;
    let func_ops = replayed.image.function_ops(func_index);
    let op_hints = arith_operand_type_hints(&replayed.image, func_index);

    arinsal_beamjit::with_function_assembler(jit, &replayed.stp, |ba| {
        let (mut stats, mut pc_entries, resume_labels, trap) = lower::emit_ir_into_assembler(
            ba,
            ir,
            targets,
            installed.code_hdr,
            &installed.labels,
            build_stats,
            &op_hints,
            func_ops,
            speculate,
        )?;
        // Lowering is the first point that knows the actual register moves, folded
        // edges and omitted checks. Reject before producing an executable region.
        if require_gain && !stats.paths.admits() {
            return Err(CodegenError::RemovesNoWork);
        }
        for entry in &mut pc_entries {
            entry.baseline_offset = align_baseline_offset(func_ops, entry.baseline_offset);
        }

        ba.emit_dispatch_table();

        // The prologues and resume points branch between the module and the region directly.
        let window = arinsal_beamasm::common::tier2::tier2_region_window(
            installed.code_hdr..installed.code_hdr + installed.code_length,
        );
        let (mut region, code_size) = ba.tier2_codegen(
            area.map(|area| (area, window)),
            &Tier2Installed {
                literals: &installed.literals,
                imports: &installed.imports,
                lambdas: &installed.lambdas,
                string_table: installed.string_table,
            },
        )?;
        stats.code_size = code_size;
        let entry_raw = ba.resolve_beam_label(ArgLabel::new(ir.entry_label));
        let entry_offset = ba
            .tier2_label_offset(entry_raw)
            .expect("IR region entry label bound");

        let resume_points = resume_labels
            .iter()
            .map(|&(label, baseline_offset)| RegionResumePoint {
                region_offset: u32::try_from(
                    ba.tier2_label_offset(label).expect("resume point bound"),
                )
                .expect("region offset"),
                baseline_offset,
            })
            .collect();
        let entry_addr = region.rx_addr() + entry_offset;
        region.seal();

        Ok(CompiledIrRegion {
            func_index,
            region,
            code_size,
            entry_addr,
            baseline_entry: targets.baseline_entry,
            pc_entries: pc_entries.into_boxed_slice(),
            resume_points,
            speculative: stats.loop_typed_phis > 0 || ir.cons_loop.is_some(),
            stats,
            trap,
        })
    })
}

/// Collects per-instruction BEAM Type-chunk operand hints (`{tr, reg, type}`) on
/// arithmetic ops keyed by `op.code.start`, matching baseline `instr_arith.cpp`'s
/// `exact_type` operand checks (e.g. `always_one_of(NUMBER)` single-bit tag tests).
#[allow(non_upper_case_globals)]
pub(crate) fn arith_operand_type_hints(
    image: &crate::image::ModuleImage,
    func_index: usize,
) -> HashMap<u32, [TypeFact; 2]> {
    let mut hints = HashMap::new();
    let fact_of = |arg: arinsal_beamasm::common::args::ArgVal| -> TypeFact {
        let ti = arg.type_index();
        if ti == 0 {
            TypeFact::ANY
        } else {
            type_fact_from_arg_type(&image.type_entry(ti))
        }
    };
    for op in image.function_ops(func_index) {
        let Some((lhs, rhs)) = crate::build::arith_operand_args(op) else {
            continue;
        };
        let pair = [fact_of(lhs), rhs.map_or(TypeFact::ANY, fact_of)];
        if !pair[0].is_any() || !pair[1].is_any() {
            hints.insert(op.code.start, pair);
        }
    }
    hints
}

/// Rounds a baseline instruction start offset up to a 4-byte CP boundary inside its emitted
/// `[code.start, code.end)` span so `is_cp(code_hdr + aligned)` holds while `lookup_loc`
/// resolves the exact same source line.
pub(crate) fn align_baseline_offset(func_ops: &[crate::image::ImageOp], off: u32) -> u32 {
    let idx = func_ops.partition_point(|op| op.code.start < off);
    for op in &func_ops[idx..] {
        if op.code.start > off {
            break;
        }
        if op.code.end > off {
            let aligned = (off + 3) & !3;
            if aligned < op.code.end {
                return aligned;
            }
            break;
        }
    }
    off
}
