//! Function images for tier-2, built by replaying the native loader into a scratch
//! assembler. Installed relocation operands come from the loaded module.
// Anchors: erts/emulator/beam/beam_load.c (erts_prepare_loading, load_code) and
// erts/emulator/beam/jit/asm_load.c (beam_load_prepare_emit, beam_load_emit_op), OTP-29.1.1.

use arinsal_beamasm::common::args::{ArgVal, Type};
use arinsal_beamasm::common::beam_asm_h::{
    BEAM_ASM_FUNC_PROLOGUE_SIZE, FUNC_INFO_BYTES, NIFABLE_BODY_OFFSET,
};
use arinsal_beamasm::common::beam_code::BeamCodeHeader;
use arinsal_beamasm::common::types::ArgType;
use arinsal_beamops::beam_opcodes::{
    op_aligned_label_Lt, op_i_breakpoint_trampoline, op_i_func_label_L, op_i_test_yield,
    op_int_code_end, op_label_L, op_nif_start,
};
use arinsal_beamops::{BeamOpArg, LoaderState, ReadStep, TAG_F};
use arinsal_beamops::{BeamReplaySource, ModuleLiteral};
use arinsal_opt_ir::{BSF_LITTLE, BSF_SIGNED, Reg, TypeFact};
use arinsal_term::{Term, atoms};
use arinsal_thr_progress::{UnmanagedDelay, erts_thr_progress_unmanaged_delay};
use smallvec::SmallVec;
use std::collections::HashMap;
use std::ops::Range;

/// The operands of an [`ImageOp`]: inline up to the operand count of most instructions, so
/// recording a module's instructions allocates for the few long ones only (`select_val`
/// lists, `i_bs_match` commands).
pub type ImageArgs = SmallVec<[ArgVal; 4]>;

/// The register cache of an [`ImageOp`]: inline up to the entries the cache usually holds.
pub type ImageCache = SmallVec<[(Reg, u8); 2]>;

/// One specific instruction of a replayed module.
#[derive(Clone, Debug)]
pub struct ImageOp {
    /// `stp->specific_op`.
    pub specific: u16,
    /// The operands of native emission.
    pub args: ImageArgs,
    /// The instruction's code, as offsets from the code header.
    pub code: Range<u32>,
    /// The BEAM registers the baseline's register cache (`reg_cache`) holds in machine
    /// registers where this instruction's code ends, as `(register, machine register id)`:
    /// the next instruction may read them there, so a region exit entering the baseline at
    /// that offset loads them first.
    pub cached_after: ImageCache,
}

// Port of erts/emulator/beam/jit/{x86,arm}/beam_asm_module.cpp (emit_label,
// emit_aligned_label, emit_i_func_label), OTP-29.1.1. The binding is at the end of the
// emission span.
#[allow(non_upper_case_globals)]
pub(crate) fn label_offset(op: &ImageOp) -> Option<(u32, u32)> {
    matches!(
        op.specific,
        op_label_L | op_aligned_label_Lt | op_i_func_label_L
    )
    .then(|| (op.args[0].val as u32, op.code.end))
}

/// One function of a replayed module.
#[derive(Clone, Debug, Default)]
pub struct ImageFunction {
    /// Its `ErtsCodeInfo`, as an offset from the code header.
    pub code_info: u32,
    /// Its instructions in [`ModuleImage::ops`]: from its `i_func_label_L` up to the next
    /// function's `i_func_label_L` (or the end of the module, `int_code_end` included when the
    /// replay emitted every function, for the last function). Empty for a function the replay
    /// did not emit. The `i_func_label_L` of a function emitted after
    /// one that was not starts at the function's `ErtsCodeInfo`: the alignment padding before
    /// it is code of the function before.
    pub ops: Range<u32>,
    /// Its entry label (the label after `func_info`) and arity, read from the generic code
    /// of every function, emitted or not.
    pub entry_label: u32,
    pub arity: u16,
    /// Its function label (the label before `func_info`).
    pub func_label: u32,
    /// The entry labels it calls or tail-calls (`call`, `call_only`, `call_last`), each once,
    /// in code order.
    pub local_calls: Vec<u32>,
}

/// The functions a replay emits (indices in code order), and where the load placed every
/// function (`functions[i] - code_hdr`, then the end of the code): the replay stands for the
/// code of the others with filler and binds their labels where the load bound them.
#[derive(Clone, Copy, Debug)]
pub struct Emitted<'a> {
    pub installed: &'a [u32],
    pub functions: &'a [u32],
}

/// A replayed module: every instruction the load emitted, by function.
#[derive(Clone, Debug, Default)]
pub struct ModuleImage {
    pub ops: Vec<ImageOp>,
    pub functions: Vec<ImageFunction>,
    /// Arity of each entry in the module's import table (`ImpT`, `BeamFile.imports`).
    pub import_arities: Box<[u16]>,
    /// `(module, function)` atoms of each entry in the module's import table, as `i_func_info`
    /// carries them: a function's own entry names a self call through its export.
    pub import_names: Box<[(u64, u64)]>,
    /// Whether each import is a BIF that always raises (the loader's `is_exit_bif`): its
    /// `call_light_bif` ends the path, the loader dropped the `deallocate; return` after it.
    pub exit_imports: Box<[bool]>,
    /// Decoded `Type` chunk entries (`BeamFile.types`), indexed by register operand
    /// `type_index` (`0` is always `ArgType::ANY`).
    pub types: Box<[ArgType]>,
    /// Type facts for the module's static literals (`Const::Literal(idx)` for `idx >= 0`).
    pub static_literal_types: Box<[TypeFact]>,
    /// Type facts for the module's dynamic literals (`Const::Literal(idx)` for `idx < 0`,
    /// indexed by `(!idx) as usize`).
    pub dynamic_literal_types: Box<[TypeFact]>,
    /// Bit-syntax flag masks (`BSF_LITTLE | BSF_SIGNED`) decoded from literal flag lists
    /// (`[little, signed, ...]`) for `i_bs_match` integer/binary commands.
    pub static_literal_bs_flags: Box<[u8]>,
    pub dynamic_literal_bs_flags: Box<[u8]>,
    /// The end of the code (`functions[num_functions]`), as an offset from the code header.
    pub code_end: u32,
}

/// The BEAM registers `stp->ba`'s register cache holds at the offset just emitted. A slot no
/// [`Reg`] names (an X register past the modelled ones) belongs to a function the builder
/// never builds, since an instruction of it named that register.
fn cached_registers(stp: &LoaderState) -> ImageCache {
    use arinsal_beamasm::common::tier2::CachedSlot;
    use arinsal_opt_ir::Y0;
    let ba = arinsal_beamjit::beamasm_ba(stp).expect("stp->ba of beam_load_prepare_emit");
    ba.cached_beam_registers()
        .filter_map(|(slot, gp)| {
            let reg = match slot {
                CachedSlot::X(i) => Reg::try_from(i).ok().filter(|&r| r < Y0)?,
                CachedSlot::Y(i) => Reg::try_from(i).ok().filter(|&r| r < Y0)? + Y0,
            };
            Some((reg, gp))
        })
        .collect()
}

/// Patch-site layout extracted from a replayed module assembler before it is deleted, so a
/// single-function emit can read installed literals and strings from the loaded code and
/// bind external labels and catch tags to the installed instance's exact addresses.
#[derive(Clone, Debug)]
pub struct ModulePatchLayout {
    /// Offset of every bound BEAM label relative to `code_hdr`.
    pub labels: HashMap<u32, u32>,
    /// Offset of every lambda trampoline relative to `code_hdr` (`None` if unbound).
    pub lambda_trampolines: Vec<Option<u32>>,
    /// One `(site_offset_from_code_hdr, val_offs)` if the module references its string table.
    pub string_site: Option<(usize, usize)>,
    /// Total number of `PatchCatch` entries in the module.
    pub catch_count: usize,
}

/// The replayed module and its loader tables for optimizing compilation.
pub struct ReplayedModule {
    pub image: ModuleImage,
    pub stp: Box<LoaderState>,
    /// Every static and dynamic literal index with its place in the module's literal area.
    pub literals: Vec<(i64, ModuleLiteral)>,
    pub layout: ModulePatchLayout,
}

impl ReplayedModule {
    /// Run the native loader front half without publishing executable code: every function
    /// when `emitted` is `None`, else the functions it names (see [`Recorder`]). The source is
    /// the input the instance's load read and emitted with the same flags, so the replay reads
    /// and emits it as the load did. The caller keeps the installed literal area alive during
    /// replay and any subsequent use of its terms.
    // Port of erts/emulator/beam/beam_load.c (load_code), OTP-29.1.1.
    pub fn new(
        jit: &arinsal_beamjit::BeamJit,
        source: &BeamReplaySource,
        checksum: [u8; 16],
        line_breakpoints: bool,
        coverage_mode: arinsal_beamops::CoverageMode,
        emitted: Option<Emitted<'_>>,
    ) -> Self {
        let mut stp = Box::new(LoaderState::new());
        let chunks = source.chunks();
        let literals = arinsal_beamops::beamfile_read_tier2(&mut stp.beam, source, &chunks)
            .expect("the chunks the instance's load read");
        stp.module = stp.beam.module.word();
        stp.beam.checksum = checksum;
        let result = Self::record(
            jit,
            &mut stp,
            &chunks,
            line_breakpoints,
            coverage_mode,
            emitted,
        );
        arinsal_beamjit::beamasm_delete_assembler(&mut stp);
        let (image, layout) = result.expect("the code the instance's load emitted");
        stp.beam.code.data = std::ptr::null();
        stp.beam.strings = arinsal_beam::DataChunk::new(&[]);
        Self {
            image,
            stp,
            literals,
            layout,
        }
    }

    fn record(
        jit: &arinsal_beamjit::BeamJit,
        stp: &mut LoaderState,
        bytes: &[u8],
        line_breakpoints: bool,
        coverage_mode: arinsal_beamops::CoverageMode,
        emitted: Option<Emitted<'_>>,
    ) -> Result<(ModuleImage, ModulePatchLayout), arinsal_beamops::LoadCodeError> {
        // Preparation reads the active export table for imports. Thereafter the replay
        // releases the delay at every function boundary.
        {
            let _delay = erts_thr_progress_unmanaged_delay();
            arinsal_beamjit::beam_load_prepare_emit(
                jit,
                stp,
                None,
                line_breakpoints,
                coverage_mode,
            )?;
        }
        let num_functions = stp.beam.code.function_count as usize;
        let header_size = std::mem::size_of::<BeamCodeHeader>() + 8 * num_functions;
        let header = emit_offset(stp) - header_size;
        let mut trampolines: Vec<u32> = stp
            .beam
            .lambdas
            .entries()
            .iter()
            .filter(|lambda| lambda.num_free > 0)
            .map(|lambda| lambda.label as u32)
            .collect();
        trampolines.sort_unstable();
        let mut recorder = Recorder {
            code_index: None,
            emitted,
            last_requested: emitted.map_or(usize::MAX, |e| {
                e.functions.iter().copied().max().map_or(0, |f| f as usize)
            }),
            trampolines,
            wanted: Vec::new(),
            header,
            functions: Vec::with_capacity(num_functions),
            code_infos: vec![None; num_functions],
            expect_entry: false,
            catches: 0,
            loading: true,
            selected: 0,
            emitting: None,
            unbound: 0,
            ops: Vec::new(),
            code_end: header_size as u32,
            end: None,
        };
        arinsal_beamjit::replay_code(stp, bytes, &mut recorder)?;
        let Recorder {
            code_index,
            functions,
            code_infos,
            ops,
            end,
            catches,
            ..
        } = recorder;
        drop(code_index);
        let mut image = ModuleImage {
            ops,
            functions,
            ..ModuleImage::default()
        };
        // A function the replay did not emit stands where the load placed it.
        let mut cursor = 0;
        for (index, function) in image.functions.iter_mut().enumerate() {
            match code_infos.get(index).copied().flatten() {
                Some(code_info) => function.code_info = code_info,
                None => {
                    function.code_info = emitted.expect("a skipped function").installed[index];
                }
            }
            if function.ops.is_empty() {
                function.ops = cursor..cursor;
            }
            cursor = function.ops.end;
        }
        image.code_end = match end {
            Some(end) => end,
            None => *emitted
                .expect("a skipped end of code")
                .installed
                .last()
                .expect("the installed table ends with the end of the code"),
        };
        let imports = stp.beam.imports.entries();
        image.import_arities = imports.iter().map(|entry| entry.arity as u16).collect();
        image.import_names = imports
            .iter()
            .map(|entry| (entry.module.word(), entry.function.word()))
            .collect();
        image.exit_imports = (0..imports.len())
            .map(|index| arinsal_beamops::is_exit_bif_import(stp, index))
            .collect();
        image.types = stp
            .beam
            .types
            .entries()
            .iter()
            .map(ArgType::from_beam_type)
            .collect();
        let layout = extract_layout(stp, header, &image, catches);
        Ok((image, layout))
    }

    /// Read installed literal values while the caller pins the area through the assembler's
    /// last use of the values.
    pub fn bind_literals(&mut self, area_start: usize) {
        let literals = &self.literals;
        let values = literals
            .iter()
            .map(|&(i, literal)| {
                (
                    i,
                    arinsal_term::raw::term_from_bits(literal.term(area_start)),
                )
            })
            .collect::<Vec<_>>();
        self.bind_literal_values(&values);
    }

    fn bind_literal_values(&mut self, values: &[(i64, Term)]) {
        let (statics, dynamics) = values.split_at(values.partition_point(|(i, _)| *i >= 0));
        let statics: Vec<_> = statics.iter().map(|&(_, term)| term).collect();
        let dynamics: Vec<_> = dynamics.iter().map(|&(_, term)| term).collect();
        self.stp.beam.borrow_literals(&statics, &dynamics);
        self.image.static_literal_types =
            statics.iter().copied().map(TypeFact::from_term).collect();
        self.image.dynamic_literal_types =
            dynamics.iter().copied().map(TypeFact::from_term).collect();
        self.image.static_literal_bs_flags = statics
            .iter()
            .copied()
            .map(decode_literal_bs_flags)
            .collect();
        self.image.dynamic_literal_bs_flags = dynamics
            .iter()
            .copied()
            .map(decode_literal_bs_flags)
            .collect();
    }
}

fn emit_offset(stp: &LoaderState) -> usize {
    arinsal_beamjit::beamasm_get_offset(
        arinsal_beamjit::beamasm_ba(stp).expect("stp->ba of beam_load_prepare_emit"),
    )
}

/// Where the module's patch sites lie ([`arinsal_beamasm::common::tier2::Tier2ModuleLayout`]),
/// read from the replayed assembler before it is deleted. The labels of a function the replay
/// did not emit are its function label at its `ErtsCodeInfo` and its entry label right after
/// it (`erts_codeinfo_to_code`).
fn extract_layout(
    stp: &LoaderState,
    header: usize,
    image: &ModuleImage,
    catch_count: usize,
) -> ModulePatchLayout {
    let ba = arinsal_beamjit::beamasm_ba(stp).expect("stp->ba of beam_load_prepare_emit");
    let layout = ba.tier2_layout(header, stp.beam.lambdas.entries().len());
    let mut labels: HashMap<u32, u32> = image.ops.iter().filter_map(label_offset).collect();
    for function in &image.functions {
        labels
            .entry(function.func_label)
            .or_insert(function.code_info);
        labels
            .entry(function.entry_label)
            .or_insert(function.code_info + FUNC_INFO_BYTES as u32);
    }
    // A lambda without free variables is entered at its entry label (`BeamModuleAssembler`
    // constructor: `lambdas[i].trampoline = rawLabels[lambda.label]`); one with free variables
    // at the trampoline its function ends with, which the replay emitted if a requested
    // function names it.
    let lambda_trampolines = stp
        .beam
        .lambdas
        .entries()
        .iter()
        .zip(layout.lambda_trampolines)
        .map(|(lambda, trampoline)| match lambda.num_free {
            0 => labels.get(&(lambda.label as u32)).copied(),
            _ => trampoline,
        })
        .collect();
    ModulePatchLayout {
        labels,
        lambda_trampolines,
        string_site: layout.string_site,
        catch_count,
    }
}

/// The replay of `load_code` that builds a [`ModuleImage`]: it reads every generic
/// instruction for the function summaries (entry label, arity, local calls, catches), loads
/// the code up to the last function it emits (the transformation engine adds the file's
/// dynamic literals in the load's order and the loader state follows it), emits the
/// functions it compiles, and only reads the rest. Before a function it emits after skipped
/// ones it stands for their code with filler up to the function's installed offset and binds
/// their labels where the load bound them, so the function's code is the installed code.
/// Only where a function's code follows from the function alone (see
/// [`FUNCTIONS_STAND_ALONE`]) does it skip functions before one it emits.
///
/// A lambda with free variables is entered through a trampoline the load emits at the end of
/// the lambda's own function (`gen.func_end`, `i_lambda_trampoline`), so the replay also
/// emits the functions of the trampolines the compiled functions may name: those before the
/// last requested function (a function may name a lambda defined before it, and is read
/// after it), and those after it that an emitted function names.
/// Whether a function's code follows from the function alone. On x86 it does. On arm the
/// load pools the veneers and constants of a function and flushes each only when it falls
/// due, often inside a later function (erts/emulator/beam/jit/arm/beam_asm_module.cpp,
/// check_pending_stubs and emit_i_flush_stubs, which flushes only the stubs due within two
/// check intervals): a function's code holds the stubs of functions before it, and only a
/// replay that emits those functions gives it.
const FUNCTIONS_STAND_ALONE: bool = cfg!(target_arch = "x86_64");

struct Recorder<'a> {
    /// Covers the loader's active-export lookups on the unmanaged compiler thread.
    code_index: Option<UnmanagedDelay>,
    emitted: Option<Emitted<'a>>,
    /// The last requested function (`usize::MAX`: all).
    last_requested: usize,
    /// The entry labels of the functions that end with a lambda trampoline, sorted.
    trampolines: Vec<u32>,
    /// The entry labels of functions still to come whose trampolines a requested function
    /// names.
    wanted: Vec<u32>,
    /// `stp->ba`'s offset of the code header.
    header: usize,
    /// The functions read so far.
    functions: Vec<ImageFunction>,
    /// The `ErtsCodeInfo` offset each emitted `i_func_label` gave.
    code_infos: Vec<Option<u32>>,
    /// The next generic instruction is a function's entry label.
    expect_entry: bool,
    /// `catch` and `try` instructions read so far.
    catches: usize,
    /// Generic instructions go to the chain (until the last emitted function has ended).
    loading: bool,
    /// `i_func_label`s selected so far: the selected instructions belong to function
    /// `selected - 1`.
    selected: usize,
    /// The function whose instructions are emitted.
    emitting: Option<usize>,
    /// The functions from here on have no label bound in `stp->ba`.
    unbound: usize,
    ops: Vec<ImageOp>,
    /// The end of the last emitted instruction, from the code header.
    code_end: u32,
    /// The end of the code, when every function was emitted.
    end: Option<u32>,
}

impl Recorder<'_> {
    fn emits(&mut self, function: usize) -> bool {
        let Some(emitted) = self.emitted else {
            return true;
        };
        let label = self.functions[function].entry_label;
        if let Some(i) = self.wanted.iter().position(|&wanted| wanted == label) {
            self.wanted.swap_remove(i);
            return true;
        }
        // Every function loaded is emitted when one's code holds the stubs of those before.
        !FUNCTIONS_STAND_ALONE
            || emitted.functions.contains(&(function as u32))
            || (function < self.last_requested && self.trampolines.binary_search(&label).is_ok())
    }

    /// Notes the trampolines `args` of a requested function name whose functions are still
    /// to come (the functions selected so far are before the last requested function, so
    /// those that end with a trampoline were emitted).
    fn want_trampolines(&mut self, stp: &LoaderState, args: &[ArgVal]) {
        let lambdas = stp.beam.lambdas.entries();
        for arg in args.iter().filter(|arg| arg.ty == Type::FunEntry) {
            let label = lambdas[arg.val as usize].label as u32;
            let selected = &self.functions[..self.selected];
            if self.trampolines.binary_search(&label).is_ok()
                && !self.wanted.contains(&label)
                && !selected.iter().any(|f| f.entry_label == label)
            {
                self.wanted.push(label);
            }
        }
    }

    /// Stands for the code of the functions from `self.unbound` up to `function` in
    /// `stp->ba`: filler, with their function and entry labels bound at their installed
    /// offsets, up to `function`'s `ErtsCodeInfo`; then positions the loader there.
    #[cfg(target_arch = "x86_64")]
    fn skip_to(&mut self, stp: &mut LoaderState, function: usize) {
        let installed = self.emitted.expect("a skipped function").installed;
        let header = self.header;
        let ba = arinsal_beamjit::beamasm_ba_mut(stp).expect("stp->ba of beam_load_prepare_emit");
        for (index, skipped) in self
            .functions
            .iter()
            .enumerate()
            .take(function)
            .skip(self.unbound)
        {
            let code_info = header + installed[index] as usize;
            if self.code_infos[index].is_none() {
                ba.tier2_skip_to(code_info);
                ba.tier2_bind_label(skipped.func_label);
            }
            ba.tier2_skip_to(code_info + FUNC_INFO_BYTES);
            ba.tier2_bind_label(skipped.entry_label);
        }
        ba.tier2_skip_to(header + installed[function] as usize);
        self.code_end = installed[function];
        stp.seek_function(function);
    }
}

impl arinsal_beamjit::Replay for Recorder<'_> {
    #[allow(non_upper_case_globals)]
    fn read(&mut self, _: &LoaderState, opcode: i32, args: &[BeamOpArg]) -> ReadStep {
        use arinsal_beamops::erts_tables::{
            GENOP_CALL_2, GENOP_CALL_LAST_3, GENOP_CALL_ONLY_2, GENOP_CATCH_2,
            GENOP_INT_CODE_END_0, GENOP_INT_FUNC_START_5, GENOP_LABEL_1, GENOP_TRY_2,
        };
        match opcode {
            GENOP_INT_FUNC_START_5 => {
                drop(self.code_index.take());
                if self.loading {
                    self.code_index = Some(erts_thr_progress_unmanaged_delay());
                }
                self.functions.push(ImageFunction {
                    func_label: args[0].val as u32,
                    arity: args[4].val as u16,
                    ..ImageFunction::default()
                });
                self.expect_entry = true;
            }
            GENOP_LABEL_1 if self.expect_entry => {
                let function = self.functions.last_mut().expect("int_func_start read");
                function.entry_label = args[0].val as u32;
                self.expect_entry = false;
            }
            GENOP_CALL_2 | GENOP_CALL_ONLY_2 | GENOP_CALL_LAST_3 if args[1].ty == TAG_F => {
                let label = args[1].val as u32;
                let function = self.functions.last_mut().expect("a call in a function");
                if !function.local_calls.contains(&label) {
                    function.local_calls.push(label);
                }
            }
            GENOP_CATCH_2 | GENOP_TRY_2 => self.catches += 1,
            GENOP_INT_CODE_END_0 if !self.loading => return ReadStep::End,
            _ => {}
        }
        if self.loading {
            ReadStep::Load
        } else {
            ReadStep::Drop
        }
    }

    fn emit(&mut self, stp: &mut LoaderState, specific: u16) -> bool {
        if specific != op_i_func_label_L {
            if self.emitting.is_none() && specific == op_nif_start {
                stp.mark_nif();
            }
            return self.emitting.is_some();
        }
        let function = self.selected;
        self.selected += 1;
        let after_emitted = self.emitting.is_some();
        if self.emits(function) {
            #[cfg(target_arch = "x86_64")]
            if !after_emitted && self.emitted.is_some() {
                self.skip_to(stp, function);
            }
            self.emitting = Some(function);
            self.unbound = function + 1;
            return true;
        }
        self.emitting = None;
        // The generators follow the emitted instructions of the functions before: `gen.func_end`
        // pads a function by the count of functions and by which of them started with
        // `nif_start` (`stp->function_number`, `stp->load_hdr->are_nifs`).
        stp.seek_function(function + 1);
        // The label of the function after an emitted one ends that function's code.
        after_emitted
    }

    fn record(&mut self, stp: &LoaderState, specific: u16, args: &[ArgVal]) -> bool {
        let end = (emit_offset(stp) - self.header) as u32;
        let start = std::mem::replace(&mut self.code_end, end);
        let op_index = self.ops.len() as u32;
        if specific == op_i_func_label_L {
            let function = self.selected - 1;
            self.code_infos[function] = Some(end);
            if self.emitting != Some(function) {
                // Past the last requested function and the trampolines wanted nothing is
                // emitted any more.
                self.loading = function < self.last_requested || !self.wanted.is_empty();
                return self.loading;
            }
            self.functions[function].ops = op_index..op_index;
        }
        let Some(function) = self.emitting else {
            return true;
        };
        if specific == op_int_code_end && self.emitted.is_some() {
            // The code after the last function (the module's dispatch table, up to
            // `module_end`) follows from every function: only a replay of all of them has it.
            return true;
        }
        // Only the requested functions are compiled: the trampolines they name.
        if self
            .emitted
            .is_some_and(|e| e.functions.contains(&(function as u32)))
        {
            self.want_trampolines(stp, args);
        }
        let op = ImageOp {
            specific,
            args: ImageArgs::from_slice(args),
            code: start..end,
            cached_after: cached_registers(stp),
        };
        self.ops.push(op);
        self.functions[function].ops.end = op_index + 1;
        if specific == op_int_code_end {
            self.end = Some(end);
        }
        true
    }
}

impl ModuleImage {
    /// The BEAM registers the baseline holds in machine registers where it enters the
    /// instruction at offset `pc` (the register cache of the code that ends there; nothing
    /// after a label). The instructions' code follows in emission order, so the last one ending
    /// at `pc` is the one the cache stands after.
    pub fn cached_at(&self, pc: u32) -> &[(Reg, u8)] {
        let i = self.ops.partition_point(|op| op.code.end <= pc);
        match i.checked_sub(1).map(|i| &self.ops[i]) {
            Some(op) if op.code.end == pc => &op.cached_after,
            _ => &[],
        }
    }

    /// The first function whose Erlang body begins inside the bytes `load_nif` writes
    /// (`NIFABLE_BODY_OFFSET` from its entry), as text, in a module that may load NIFs.
    ///
    /// The code of a function is emitted in order, so when its yield test begins right behind
    /// the breakpoint trampoline and ends at or behind that offset, every later instruction of
    /// the function, with its labels and the return addresses of its calls, lies behind the
    /// bytes too: no process that is scheduled out holds an address in them. With function
    /// coverage the store of the counter belongs to the yield test and follows the offset.
    pub fn body_under_call_nif(&self, coverage: bool) -> Option<String> {
        (0..self.functions.len()).find_map(|index| {
            let ops = self.function_ops(index);
            let trampoline = ops
                .iter()
                .position(|op| op.specific == op_i_breakpoint_trampoline)?;
            let entry = ops[trampoline].code.start as usize;
            // A BIF has `call_bif_mfa` in place of the test, and nothing to resume at.
            let test = ops[trampoline + 1..]
                .iter()
                .find(|op| !op.code.is_empty())
                .filter(|op| op.specific == op_i_test_yield)?;
            let (start, end) = (test.code.start as usize, test.code.end as usize);
            let body = entry + NIFABLE_BODY_OFFSET;
            let behind = if coverage { end >= body } else { end == body };
            (start != entry + BEAM_ASM_FUNC_PROLOGUE_SIZE || !behind).then(|| {
                format!(
                    "function {index}: entry {entry}, yield test {start}..{end}, body expected at {body}"
                )
            })
        })
    }

    /// The instructions of function `index`.
    pub fn function_ops(&self, index: usize) -> &[ImageOp] {
        let ops = &self.functions[index].ops;
        &self.ops[ops.start as usize..ops.end as usize]
    }

    /// The `Type` chunk entry at `type_index` (`ArgType::ANY` when `0` or absent).
    #[inline]
    pub fn type_entry(&self, type_index: u32) -> ArgType {
        self.types
            .get(type_index as usize)
            .copied()
            .unwrap_or(ArgType::ANY)
    }

    /// Exact type fact for literal table index `index` (positive: static, negative: dynamic `~i`).
    #[inline]
    pub fn literal_type(&self, index: i64) -> TypeFact {
        if index >= 0 {
            self.static_literal_types
                .get(index as usize)
                .copied()
                .unwrap_or(TypeFact::ANY)
        } else {
            self.dynamic_literal_types
                .get((!index) as usize)
                .copied()
                .unwrap_or(TypeFact::ANY)
        }
    }

    /// Decoded bit-syntax flags (`BSF_LITTLE | BSF_SIGNED`) for literal table index `index`.
    #[inline]
    pub fn literal_bs_flags(&self, index: i64) -> u8 {
        if index >= 0 {
            self.static_literal_bs_flags
                .get(index as usize)
                .copied()
                .unwrap_or(0)
        } else {
            self.dynamic_literal_bs_flags
                .get((!index) as usize)
                .copied()
                .unwrap_or(0)
        }
    }
}

/// Decodes a literal bit-syntax flag list (`[little, signed, native, ...]`) into `BSF_*` bits.
// Port of `erts/emulator/beam/jit/beam_jit_bs.cpp` (`beam_jit_bs_get_flags`), OTP-29.1.1.
fn decode_literal_bs_flags(mut term: Term) -> u8 {
    use arinsal_term::raw::Cons;
    let mut flags = 0u8;
    while let Ok(cell) = Cons::try_from(term) {
        let elem = cell.head();
        if elem == Term::atom(atoms::LITTLE) || elem == Term::atom(atoms::NATIVE) {
            flags |= BSF_LITTLE;
        } else if elem == Term::atom(atoms::SIGNED) {
            flags |= BSF_SIGNED;
        }
        term = cell.tail();
    }
    if term == Term::NIL { flags } else { 0 }
}
